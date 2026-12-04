//! Триггер «сменилось активное окно» без X11 — через KWin-скрипт.
//!
//! Зачем: на Wayland `_NET_ACTIVE_WINDOW` для нативных окон равен `0x0`,
//! а публичного API активного окна у KWin нет. Зато KWin умеет исполнять
//! пользовательские скрипты (`org.kde.KWin.Scripting`), а из скрипта можно
//! вызвать D-Bus-метод. Схема:
//!
//! ```text
//! KWin ──workspace.windowActivated──▶ скрипт ──callDBus──▶ наш сервис
//!                                                          │
//!                                                   Signal::Focus
//! ```
//!
//! Работает и в KDE X11, и в KDE Wayland (KWin там один и тот же).
//! Скрипт безвреден: он только вызывает наш метод и ничего не меняет.

use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Context, Result};
use zbus::interface;

/// Наш сервис, в который стучится KWin-скрипт.
const SERVICE: &str = "org.layoutindicator.Focus";
const PATH: &str = "/Focus";
const IFACE: &str = "org.layoutindicator.Focus";
/// Имя скрипта в KWin (по нему же выгружаем).
const SCRIPT_NAME: &str = "layout-indicator-focus";

const SCRIPT: &str = r#"
// Сгенерировано layout-indicator. Сообщает о смене активного окна
// и о его полноэкранном состоянии. Ничего в системе не меняет.
function layoutIndicatorActiveWindow() {
    if (workspace.activeWindow) {
        return workspace.activeWindow;
    }
    return workspace.activeClient ? workspace.activeClient : null;
}

function layoutIndicatorReportState(window) {
    var active = layoutIndicatorActiveWindow();
    if (window && active && window !== active) {
        return; // состояние неактивного окна нам не нужно
    }
    callDBus(
        "org.layoutindicator.Focus",
        "/Focus",
        "org.layoutindicator.Focus",
        "WindowState",
        window && window.fullScreen ? true : false
    );
}

function layoutIndicatorReportGeometry(window) {
    var target = window || layoutIndicatorActiveWindow();
    if (!target || !target.frameGeometry) {
        return;
    }
    var geometry = target.frameGeometry;
    callDBus(
        "org.layoutindicator.Focus",
        "/Focus",
        "org.layoutindicator.Focus",
        "WindowGeometry",
        geometry.x,
        geometry.y,
        geometry.width,
        geometry.height
    );
}

function layoutIndicatorActivated(window) {
    callDBus(
        "org.layoutindicator.Focus",
        "/Focus",
        "org.layoutindicator.Focus",
        "WindowActivated"
    );
    layoutIndicatorReportState(window);
    layoutIndicatorReportGeometry(window);
}

function layoutIndicatorTrack(window) {
    if (window && window.frameGeometryChanged) {
        window.frameGeometryChanged.connect(function () {
            if (window === layoutIndicatorActiveWindow()) {
                layoutIndicatorReportGeometry(window);
            }
        });
    }
    if (!window || !window.fullScreenChanged) {
        return;
    }
    window.fullScreenChanged.connect(function () {
        layoutIndicatorReportState(window);
    });
}

// Первичный отчёт: активное окно уже могло быть в фокусе до загрузки скрипта.
// Событие WindowActivated здесь не шлём, чтобы не показывать бейдж на старте.
layoutIndicatorReportGeometry(layoutIndicatorActiveWindow());
layoutIndicatorReportState(layoutIndicatorActiveWindow());

// KWin 5.25+/6 — windowActivated/windowAdded, KWin 5.x — clientActivated/clientAdded.
if (workspace.windowActivated) {
    workspace.windowActivated.connect(layoutIndicatorActivated);
    workspace.windowAdded.connect(layoutIndicatorTrack);
} else if (workspace.clientActivated) {
    workspace.clientActivated.connect(layoutIndicatorActivated);
    workspace.clientAdded.connect(layoutIndicatorTrack);
}
"#;

/// Активное окно развёрнуто на весь экран (по данным KWin).
///
/// Обновляется методом [`FocusService::window_state`] — его вызывает скрипт
/// при активации окна и при смене его полноэкранного состояния.
static ACTIVE_FULLSCREEN: AtomicBool = AtomicBool::new(false);

/// Полноэкранное ли сейчас активное окно (KDE, включая Wayland).
pub fn active_fullscreen() -> bool {
    ACTIVE_FULLSCREEN.load(Ordering::Relaxed)
}

/// Геометрия активного окна `(x, y, ширина, высота)` в координатах экрана.
static ACTIVE_WINDOW_RECT: Mutex<Option<(i32, i32, i32, i32)>> = Mutex::new(None);

/// Геометрия активного окна по данным KWin (KDE, включая Wayland).
pub fn active_window_rect() -> Option<(i32, i32, i32, i32)> {
    ACTIVE_WINDOW_RECT.lock().ok().and_then(|rect| *rect)
}

/// Доступен ли KWin с scripting-интерфейсом (KDE, X11 или Wayland).
pub fn available() -> bool {
    let Ok(connection) = zbus::blocking::Connection::session() else {
        return false;
    };
    let Ok(bus) = zbus::blocking::fdo::DBusProxy::new(&connection) else {
        return false;
    };
    bus.name_has_owner("org.kde.KWin".try_into().expect("имя D-Bus"))
        .unwrap_or(false)
}

/// Запустить слежение. Возвращает `false`, если подписаться не удалось —
/// тогда вызывающий использует X11-путь.
pub fn spawn(tx: mpsc::Sender<()>) -> bool {
    let handle = std::thread::Builder::new()
        .name("focus-kwin".into())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(err) => {
                    crate::log::info(&format!("фокус: нет tokio-рантайма: {err}"));
                    return;
                }
            };
            let result = runtime.block_on(serve(tx));
            if let Err(err) = result {
                crate::log::info(&format!("фокус: KWin-скрипт не подключён: {err}"));
            }
        });

    handle.is_ok()
}

async fn serve(tx: mpsc::Sender<()>) -> Result<()> {
    let connection = zbus::Connection::session()
        .await
        .context("нет сессионной шины D-Bus")?;
    connection
        .request_name(SERVICE)
        .await
        .context("не удалось занять имя D-Bus")?;

    let service = FocusService { tx: Mutex::new(tx) };
    connection
        .object_server()
        .at(PATH, service)
        .await
        .context("регистрация D-Bus-объекта")?;

    let script = write_script()?;
    load_script(&connection, &script).await?;
    crate::log::debug("фокус: KWin-скрипт загружен");

    // Держим соединение живым: zbus обслуживает входящие вызовы сам.
    std::future::pending::<()>().await;
    Ok(())
}

/// Выгрузить скрипт из KWin (best effort, при выходе).
pub fn unload() {
    let Ok(connection) = zbus::blocking::Connection::session() else {
        return;
    };
    let Ok(proxy) = zbus::blocking::Proxy::new(
        &connection,
        "org.kde.KWin",
        "/Scripting",
        "org.kde.kwin.Scripting",
    ) else {
        return;
    };
    let _ = proxy.call::<_, _, bool>("unloadScript", &(SCRIPT_NAME,));
}

struct FocusService {
    tx: Mutex<mpsc::Sender<()>>,
}

#[interface(name = "org.layoutindicator.Focus")]
impl FocusService {
    /// Вызывается KWin-скриптом при смене активного окна.
    fn window_activated(&self) {
        if let Ok(tx) = self.tx.lock() {
            let _ = tx.send(());
        }
    }

    /// Геометрия активного окна (KWin-скрипт).
    fn window_geometry(&self, x: i32, y: i32, width: i32, height: i32) {
        if width <= 0 || height <= 0 {
            return;
        }
        if let Ok(mut rect) = ACTIVE_WINDOW_RECT.lock() {
            *rect = Some((x, y, width, height));
        }
    }

    /// Полноэкранное состояние активного окна (KWin-скрипт).
    fn window_state(&self, fullscreen: bool) {
        if ACTIVE_FULLSCREEN.swap(fullscreen, Ordering::Relaxed) != fullscreen {
            crate::log::debug(&format!("фокус: активное окно fullscreen = {fullscreen}"));
        }
    }
}

fn script_path() -> PathBuf {
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("layout-indicator").join("kwin-focus.js")
}

fn write_script() -> Result<PathBuf> {
    let path = script_path();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("каталог {}", dir.display()))?;
    }
    std::fs::write(&path, SCRIPT).with_context(|| format!("запись {}", path.display()))?;
    Ok(path)
}

async fn load_script(connection: &zbus::Connection, path: &std::path::Path) -> Result<()> {
    let proxy = zbus::Proxy::new(
        connection,
        "org.kde.KWin",
        "/Scripting",
        "org.kde.kwin.Scripting",
    )
    .await
    .context("прокси org.kde.kwin.Scripting")?;

    let path = path.to_string_lossy().to_string();

    // Перезагружаем всегда: после падения процесса в KWin мог остаться старый скрипт.
    if let Ok(true) = proxy
        .call::<_, _, bool>("isScriptLoaded", &(SCRIPT_NAME,))
        .await
    {
        let _ = proxy
            .call::<_, _, bool>("unloadScript", &(SCRIPT_NAME,))
            .await;
    }

    proxy
        .call::<_, _, i32>("loadScript", &(path, SCRIPT_NAME))
        .await
        .context("loadScript")?;

    // start() запускает загруженные, но ещё не запущенные скрипты.
    proxy
        .call::<_, _, ()>("start", &())
        .await
        .context("start")?;

    // Дадим KWin мгновение на инициализацию скрипта.
    tokio::time::sleep(Duration::from_millis(150)).await;
    Ok(())
}
