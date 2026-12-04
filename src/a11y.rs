//! Позиция текстовой каретки через AT-SPI2.
//!
//! Работает только если в сессии включён `org.a11y.Status.IsEnabled` **и**
//! приложение запущено после включения (см. docs/spike-report.md, M0-05).
//! Если каретку получить не удалось — вызывающий код откатывается на курсор мыши.
//!
//! Все D-Bus вызовы выполняются в отдельном потоке с tokio-рантаймом, чтобы
//! зависшее приложение не блокировало демон.

use std::collections::VecDeque;
use std::sync::{Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use atspi::events::ObjectEvents;
use atspi::proxy::accessible::ObjectRefExt;
use atspi::{AccessibilityConnection, CoordType, State};
use futures_util::StreamExt;

/// Бюджет обхода дерева — защита от гигантских UI.
const NODE_BUDGET: usize = 8000;

/// Сколько ждать весь поиск.
const SEARCH_TIMEOUT: Duration = Duration::from_millis(800);

/// Подробный лог AT-SPI (`LAYOUT_INDICATOR_A11Y_DEBUG=1`).
fn trace() -> bool {
    static TRACE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *TRACE.get_or_init(|| std::env::var("LAYOUT_INDICATOR_A11Y_DEBUG").is_ok())
}

/// Бюджет на один узел обхода: зависшее приложение не должно блокировать поиск.
const NODE_TIMEOUT: Duration = Duration::from_millis(300);

/// Пауза перед переподключением к AT-SPI (шина может перезапускаться).
const A11Y_RETRY: Duration = Duration::from_secs(5);

/// Если событий нет дольше этого времени — проверяем, живо ли соединение.
const A11Y_HEALTH: Duration = Duration::from_secs(30);

/// Не чаще раза в 100 мс обновляем позицию каретки по `text-caret-moved`.
const CARET_THROTTLE: Duration = Duration::from_millis(100);

/// Прямоугольник в координатах экрана.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

enum Request {
    CaretRect(mpsc::Sender<Option<Rect>>),
    /// Каретка у последнего найденного текстового объекта (быстро, без обхода).
    CaretNow(mpsc::Sender<Option<Rect>>),
}

/// Последний текстовый объект (bus-имя, путь) — общий для слушателя и воркера.
///
/// Позволяет спросить каретку напрямую в момент показа: события AT-SPI
/// в некоторых сессиях приходят нестабильно.
static LAST_TEXT: Mutex<Option<(String, String)>> = Mutex::new(None);

/// Известен ли последний текстовый объект (значит, AT-SPI что-то находил).
pub fn has_last_text() -> bool {
    LAST_TEXT.lock().map(|slot| slot.is_some()).unwrap_or(false)
}

fn remember_text(destination: String, path: String) {
    if let Ok(mut slot) = LAST_TEXT.lock() {
        *slot = Some((destination, path));
    }
}

/// Дескриптор фонового AT-SPI-воркера.
pub struct A11y {
    tx: mpsc::Sender<Request>,
}

impl A11y {
    /// Запустить воркер. Соединение устанавливается лениво, в фоне.
    pub fn spawn() -> Self {
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || worker(rx));
        Self { tx }
    }

    /// Прямоугольник каретки в координатах экрана, если удалось получить.
    /// Каретка у последнего текстового объекта (без обхода дерева).
    pub fn caret_now(&self, timeout: Duration) -> Option<Rect> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx.send(Request::CaretNow(reply_tx)).ok()?;
        reply_rx.recv_timeout(timeout).ok().flatten()
    }

    pub fn caret_rect(&self, timeout: Duration) -> Option<Rect> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx.send(Request::CaretRect(reply_tx)).ok()?;
        reply_rx.recv_timeout(timeout).ok().flatten()
    }
}

fn worker(rx: mpsc::Receiver<Request>) {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            crate::log::debug(&format!("atspi: не удалось создать рантайм: {err}"));
            return;
        }
    };

    let connection = match runtime.block_on(AccessibilityConnection::new()) {
        Ok(connection) => connection,
        Err(err) => {
            crate::log::debug(&format!("atspi: нет соединения — {err}"));
            for request in rx {
                match request {
                    Request::CaretRect(reply) | Request::CaretNow(reply) => {
                        let _ = reply.send(None);
                    }
                }
            }
            return;
        }
    };

    for request in rx {
        match request {
            Request::CaretNow(reply) => {
                let rect = runtime.block_on(async {
                    let slot = LAST_TEXT.lock().ok().and_then(|slot| slot.clone());
                    let (destination, path) = slot?;
                    tokio::time::timeout(
                        NODE_TIMEOUT,
                        caret_at(connection.connection(), &destination, &path),
                    )
                    .await
                    .ok()
                    .flatten()
                });
                let _ = reply.send(rect);
            }
            Request::CaretRect(reply) => {
                // Диагностика: LAYOUT_INDICATOR_A11Y_TIMEOUT_MS=8000 увеличивает
                // бюджет поиска (по умолчанию 800 мс — чтобы не тормозить показ).
                let budget = std::env::var("LAYOUT_INDICATOR_A11Y_TIMEOUT_MS")
                    .ok()
                    .and_then(|value| value.parse::<u64>().ok())
                    .map(Duration::from_millis)
                    .unwrap_or(SEARCH_TIMEOUT);
                let rect = runtime.block_on(async {
                    match tokio::time::timeout(budget, find_caret(&connection, None)).await {
                        Ok(result) => result.map(|(_, _, rect)| rect),
                        Err(_) => {
                            crate::log::debug(&format!(
                                "atspi: поиск каретки прерван по таймауту ({} мс)",
                                budget.as_millis()
                            ));
                            None
                        }
                    }
                });
                let _ = reply.send(rect);
            }
        }
    }
}

fn normalize(rect: &Rect) -> Rect {
    // На практике ширина в конце строки бывает 0 — это нормально,
    // высота строки при этом осмысленная (M0-05).
    if rect.w < 0 {
        Rect {
            x: rect.x + rect.w,
            w: -rect.w,
            ..*rect
        }
    } else {
        *rect
    }
}

/// Имя приложения AT-SPI по его bus-имени (для фильтра оболочки/панелей).
async fn application_name(
    connection: &AccessibilityConnection,
    destination: &str,
) -> Option<String> {
    let root = connection.root_accessible_on_registry().await.ok()?;
    let children = root.get_children().await.ok()?;
    for child in children {
        if child.name().map(|name| name.to_string()).as_deref() != Some(destination) {
            continue;
        }
        let proxy = child
            .as_accessible_proxy(connection.connection())
            .await
            .ok()?;
        return proxy.name().await.ok();
    }
    None
}

async fn find_caret(
    connection: &AccessibilityConnection,
    only_app: Option<String>,
) -> Option<(String, String, Rect)> {
    let root = match connection.root_accessible_on_registry().await {
        Ok(root) => root,
        Err(err) => {
            crate::log::debug(&format!("atspi: корень реестра недоступен: {err}"));
            return None;
        }
    };
    let children = match root.get_children().await {
        Ok(children) => children,
        Err(err) => {
            crate::log::debug(&format!("atspi: get_children корня: {err}"));
            return None;
        }
    };
    crate::log::debug(&format!("atspi: приложений в реестре: {}", children.len()));

    // Если известен источник события — обходим только его приложение:
    // полный реестр (17+ приложений) на каждое событие слишком дорог.
    let mut queue: VecDeque<_> = children
        .into_iter()
        .filter(|child| match &only_app {
            Some(target) => child
                .name()
                .map(|name| name.to_string() == *target)
                .unwrap_or(false),
            None => true,
        })
        .collect();
    let mut visited = 0usize;
    let mut focused_seen = 0usize;

    while let Some(object) = queue.pop_front() {
        if visited >= NODE_BUDGET {
            crate::log::debug("atspi: исчерпан бюджет обхода");
            break;
        }
        visited += 1;

        let Ok(Ok(proxy)) = tokio::time::timeout(
            NODE_TIMEOUT,
            object.as_accessible_proxy(connection.connection()),
        )
        .await
        else {
            continue;
        };

        if let Ok(Ok(state)) = tokio::time::timeout(NODE_TIMEOUT, proxy.get_state()).await {
            if state.contains(State::Focused) {
                focused_seen += 1;
                if let Ok(Some(rect)) = tokio::time::timeout(NODE_TIMEOUT, caret_of(&proxy)).await {
                    crate::log::debug(&format!(
                        "atspi: каретка найдена, узлов просмотрено {visited}"
                    ));
                    let inner = proxy.inner();
                    return Some((
                        inner.destination().to_string(),
                        inner.path().to_string(),
                        normalize(&rect),
                    ));
                }
            }
        }

        if let Ok(Ok(children)) = tokio::time::timeout(NODE_TIMEOUT, proxy.get_children()).await {
            queue.extend(children);
        }
    }
    crate::log::debug(&format!(
        "atspi: каретка не найдена (узлов {visited}, focused {focused_seen})"
    ));
    None
}

/// Ищет каретку у объекта и его потомков (Qt присылает фокус на контейнер,
/// а текстовый виджет лежит внутри). Бюджет узлов ограничен.
fn caret_in_subtree<'a>(
    proxy: &'a atspi::proxy::accessible::AccessibleProxy<'a>,
    budget: &'a mut usize,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<Rect>> + 'a>> {
    Box::pin(async move {
        if *budget == 0 {
            return None;
        }
        *budget -= 1;

        if let Some(rect) = caret_of(proxy).await {
            return Some(rect);
        }
        if trace() {
            if let Ok(role) = proxy.get_role_name().await {
                crate::log::debug(&format!("atspi: узел без каретки: {role}"));
            }
        }

        let Ok(children) = proxy.get_children().await else {
            return None;
        };
        for child in children {
            let Ok(child_proxy) = child.as_accessible_proxy(proxy.inner().connection()).await
            else {
                continue;
            };
            if let Some(rect) = caret_in_subtree(&child_proxy, budget).await {
                return Some(rect);
            }
            if *budget == 0 {
                break;
            }
        }
        None
    })
}

async fn caret_of(proxy: &atspi::proxy::accessible::AccessibleProxy<'_>) -> Option<Rect> {
    let inner = proxy.inner();
    caret_at(
        inner.connection(),
        &inner.destination().to_string(),
        &inner.path().to_string(),
    )
    .await
}

/// Каретка у объекта по его адресу на шине.
///
/// `TextProxy` строится напрямую: некоторые тулкиты (Qt) не отдают список
/// интерфейсов, и `proxies.text()` на них падает, хотя Text работает.
async fn caret_at(conn: &atspi::zbus::Connection, destination: &str, path: &str) -> Option<Rect> {
    let builder = atspi::proxy::text::TextProxy::builder(conn)
        .destination(destination.to_string())
        .ok()?
        .path(path.to_string())
        .ok()?;
    let text = match builder.build().await {
        Ok(text) => text,
        Err(err) => {
            if trace() {
                crate::log::debug(&format!(
                    "atspi: TextProxy не создан {destination}{path}: {err}"
                ));
            }
            return None;
        }
    };

    let offset = match text.caret_offset().await {
        Ok(offset) => offset,
        Err(err) => {
            if trace() {
                crate::log::debug(&format!("atspi: caret_offset {destination}{path}: {err}"));
            }
            return None;
        }
    };
    if offset < 0 {
        return None;
    }

    let (x, y, w, h) = match text.get_character_extents(offset, CoordType::Screen).await {
        Ok(extents) => extents,
        Err(err) => {
            if trace() {
                crate::log::debug(&format!(
                    "atspi: character_extents {destination}{path} offset={offset}: {err}"
                ));
            }
            return None;
        }
    };

    // Мусорные координаты отбрасываем: у GTK в конце строки ширина 0,
    // у Qt высота 0 — это нормально. Невалидно, когда оба размера неположительные
    // (встречалось как (0,0,0,0)).
    if w <= 0 && h <= 0 {
        return None;
    }
    Some(Rect { x, y, w, h })
}

/// Минимальный интервал между сигналами о фокусе (антидребезг).
const FOCUS_DEBOUNCE: Duration = Duration::from_millis(120);

/// Бюджет и таймаут полного обхода дерева (дорогой путь для Qt).
const DEEP_NODE_BUDGET: usize = 6000;
const DEEP_TIMEOUT: Duration = Duration::from_millis(6000);

/// Слушать AT-SPI-события фокуса.
///
/// На каждое событие «элемент получил фокус» сразу запрашивает каретку
/// у **этого** объекта (без обхода дерева — быстро и работает с Qt, где
/// общий поиск не успевает по таймауту). В `tx` уходит прямоугольник каретки,
/// если элемент действительно текстовый.
///
/// Требует включённой accessibility; при её отсутствии подписка не удастся,
/// и функция просто завершится.
/// События, которые слушатель отдаёт главному циклу.
#[derive(Debug, Clone)]
pub enum FocusEvent {
    /// Фокус попал в текстовое поле — можно показать бейдж у каретки.
    /// Второй элемент — bus-имя приложения (чтобы не сбрасывать каретку
    /// при внутренних переходах фокуса в том же приложении).
    Field(Rect, String),
    /// Каретка сдвинулась внутри уже сфокусированного поля — только обновить позицию.
    Caret(Rect, String),
    /// Фокус ушёл туда, где каретки нет.
    NoCaret(String),
}

pub fn spawn_focus_listener(tx: mpsc::Sender<FocusEvent>, deep_search: bool) {
    thread::spawn(move || {
        let runtime = match tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime,
            Err(err) => {
                crate::log::debug(&format!("atspi-события: нет рантайма: {err}"));
                return;
            }
        };

        runtime.block_on(async move {
            // AT-SPI может отвалиться (демон шины перезапускается, accessibility
            // включают позже) — переподключаемся, а не умираем тихо.
            loop {
                let connection = match AccessibilityConnection::new().await {
                    Ok(connection) => connection,
                    Err(err) => {
                        crate::log::debug(&format!("atspi-события: нет соединения: {err}"));
                        tokio::time::sleep(A11Y_RETRY).await;
                        continue;
                    }
                };

                if let Err(err) = connection.register_event::<ObjectEvents>().await {
                    crate::log::debug(&format!(
                        "atspi-события: подписка не удалась (accessibility выключена?): {err}"
                    ));
                    tokio::time::sleep(A11Y_RETRY).await;
                    continue;
                }
                crate::log::debug("atspi-события: подписка на фокус активна");

                let stream = connection.event_stream();
                let mut events = std::pin::pin!(stream);
                let mut last = Instant::now() - FOCUS_DEBOUNCE;
                // Троттлинг обновлений каретки: события идут на каждое нажатие.
                let mut caret_last = Instant::now() - CARET_THROTTLE;
                // Найденный дорогим обходом текстовый объект запоминаем по приложению.
                let mut cache: std::collections::HashMap<String, (String, String)> =
                    std::collections::HashMap::new();
                // bus-имя приложения -> человекочитаемое имя (кэш для фильтра оболочки).
                let mut app_names: std::collections::HashMap<String, String> =
                    std::collections::HashMap::new();

                loop {
                    // Тишина в событиях — норма (фокус не менялся), но соединение
                    // может умереть молча: раз в 30 с проверяем реестр.
                    let item = match tokio::time::timeout(A11Y_HEALTH, events.next()).await {
                        Ok(item) => item,
                        Err(_) => {
                            if connection.root_accessible_on_registry().await.is_err() {
                                crate::log::debug(
                                    "atspi-события: соединение потеряно — переподключение",
                                );
                                break;
                            }
                            // Соединение живо, но события могут не приходить (шина
                            // перезапускалась) — повторяем подписку, это безопасно.
                            if let Err(err) = connection.register_event::<ObjectEvents>().await {
                                crate::log::debug(&format!(
                                    "atspi-события: переподписка не удалась: {err}"
                                ));
                            }
                            continue;
                        }
                    };
                    let Some(item) = item else {
                        break;
                    };
                    let Ok(event) = item else {
                        continue;
                    };
                    let Ok(object_event) = ObjectEvents::try_from(event) else {
                        continue;
                    };

                    // Каретка сдвинулась внутри активного поля (клик/набор текста):
                    // обновляем позицию, но бейдж не показываем.
                    if let ObjectEvents::TextCaretMoved(caret) = &object_event {
                        if caret_last.elapsed() < CARET_THROTTLE {
                            continue;
                        }
                        let destination = caret
                            .item
                            .name()
                            .map(|name| name.to_string())
                            .unwrap_or_default();
                        let path = caret.item.path().to_string();
                        if let Some(rect) =
                            caret_at(connection.connection(), &destination, &path).await
                        {
                            remember_text(destination.clone(), path.clone());
                            caret_last = Instant::now();
                            if tx
                                .send(FocusEvent::Caret(rect, destination.clone()))
                                .is_err()
                            {
                                break;
                            }
                        }
                        continue;
                    }

                    let ObjectEvents::StateChanged(state_changed) = object_event else {
                        continue;
                    };
                    if state_changed.state != State::Focused || !state_changed.enabled {
                        continue;
                    }
                    crate::log::debug(&format!(
                        "atspi: focused-событие {} path={}",
                        state_changed
                            .item
                            .name()
                            .map(|n| n.to_string())
                            .unwrap_or_default(),
                        state_changed.item.path()
                    ));
                    if last.elapsed() < FOCUS_DEBOUNCE {
                        continue;
                    }

                    let app_key = state_changed
                        .item
                        .name()
                        .map(|n| n.to_string())
                        .unwrap_or_default();

                    // Оболочка и панели: текстовых полей нет, а обход их дерева
                    // занимает секунды и блокирует обработку следующих событий.
                    let app_name = match app_names.get(&app_key) {
                        Some(name) => name.clone(),
                        None => {
                            let name = application_name(&connection, &app_key)
                                .await
                                .unwrap_or_default();
                            app_names.insert(app_key.clone(), name.clone());
                            name
                        }
                    };
                    if trace() {
                        crate::log::debug(&format!("atspi: приложение {app_key} = {app_name:?}"));
                    }
                    let shell_like = {
                        let name = app_name.to_ascii_lowercase();
                        name.contains("gnome-shell")
                            || name.contains("plasmashell")
                            || name.contains("kwin")
                    };
                    if shell_like {
                        continue;
                    }

                    // 1. Кэш: тот же текстовый объект в этом приложении.
                    if let Some((destination, path)) = cache.get(&app_key).cloned() {
                        if let Some(rect) =
                            caret_at(connection.connection(), &destination, &path).await
                        {
                            last = Instant::now();
                            if tx.send(FocusEvent::Field(rect, app_key.clone())).is_err() {
                                break;
                            }
                            continue;
                        }
                        cache.remove(&app_key);
                    }

                    // 2. Быстрый путь: объект из события и его поддерево.
                    let Ok(proxy) = state_changed
                        .item
                        .as_accessible_proxy(connection.connection())
                        .await
                    else {
                        crate::log::debug("atspi-событие: объект фокуса недоступен");
                        continue;
                    };
                    // Qt-приложения на этой платформе падают при обращении к их
                    // дереву доступности (ATK-мост Qt 5.15) — не трогаем их вовсе.
                    // Каретки у них обычно и нет; GTK работает как раньше.
                    let toolkit = proxy
                        .get_attributes()
                        .await
                        .ok()
                        .and_then(|attrs| attrs.get("toolkit").cloned())
                        .unwrap_or_default();
                    if toolkit.to_ascii_lowercase().contains("qt") {
                        crate::log::debug(&format!("atspi: Qt-приложение пропущено ({toolkit})"));
                        continue;
                    }

                    if let Some(rect) = caret_in_subtree(&proxy, &mut 12).await {
                        remember_text(
                            state_changed
                                .item
                                .name()
                                .map(|n| n.to_string())
                                .unwrap_or_default(),
                            state_changed.item.path().to_string(),
                        );
                        crate::log::debug(&format!(
                            "atspi: каретка в поле ({}, {}) {}x{}",
                            rect.x, rect.y, rect.w, rect.h
                        ));
                        last = Instant::now();
                        if tx.send(FocusEvent::Field(rect, app_key.clone())).is_err() {
                            break;
                        }
                        continue;
                    }

                    // 3. Дорогой путь: обход приложения-источника (нужен для Qt).
                    if !deep_search {
                        crate::log::debug("atspi-событие: фокус не текстовый");
                        continue;
                    }
                    let deep = tokio::time::timeout(
                        DEEP_TIMEOUT,
                        find_caret(&connection, Some(app_key.clone())),
                    )
                    .await;
                    match deep {
                        Ok(Some((destination, path, rect))) => {
                            cache.insert(app_key.clone(), (destination, path));
                            last = Instant::now();
                            if tx.send(FocusEvent::Field(rect, app_key.clone())).is_err() {
                                break;
                            }
                        }
                        _ => {
                            crate::log::debug("atspi-событие: фокус не текстовый");
                            if tx.send(FocusEvent::NoCaret(app_key.clone())).is_err() {
                                break;
                            }
                        }
                    }
                }

                // Поток событий закончился (шина/демон умерли) — переподключаемся.
                crate::log::debug("atspi-события: поток прерван, переподключение");
                tokio::time::sleep(A11Y_RETRY).await;
            }
        });
    });
}
