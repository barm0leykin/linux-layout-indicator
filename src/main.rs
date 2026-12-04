//! layout-indicator — индикатор текущей раскладки клавиатуры рядом с точкой ввода.
//!
//! Слои (см. PRD §7.1):
//!   * [`backend`]   — откуда узнать про смену раскладки (платформенно-зависимый);
//!   * [`presenter`] — политика показа (тайминги, кросс-фейд, дедупликация);
//!   * [`renderer`]  — как нарисовать поверх других окон, не мешая им;
//!   * [`config`]    — пользовательская конфигурация (YAML);
//!   * [`layout`]    — индекс группы XKB → код раскладки (`0 → EN`);
//!   * [`screen`]    — геометрия мониторов;
//!   * [`theme`]     — системная тема и палитра;
//!   * [`instance`]  — защита от второго экземпляра.

// Часть конфигурации относится к ещё не реализованным режимам (caret/window, show_on_focus).
#![allow(dead_code)]

mod a11y;
mod backend;
mod click;
mod config;
mod focus;
mod focus_kwin;
mod instance;
mod layout;
mod log;
mod notify;
mod presenter;
mod renderer;
mod screen;
mod theme;
mod tray;

use std::path::PathBuf;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result};

use backend::BackendKind;
use config::{Config, Positioning};
use instance::InstanceGuard;
use presenter::Presenter;
use renderer::wayland::WaylandOverlay;
use renderer::x11::X11Overlay;
use renderer::{Layer, render_badge};
use screen::Monitor;

/// Оверлей бейджа: нативный Wayland (layer-shell) или X11/Xwayland.
///
/// Обе реализации дают один и тот же минимальный интерфейс: показать буфер
/// в точке, скрыть, отдать геометрию. Всё, что специфично для X11 (курсор,
/// активное окно), на Wayland деградирует молча.
enum Overlay {
    Wayland(Box<WaylandOverlay>),
    X11(Box<X11Overlay>),
}

impl Overlay {
    fn draw_at(&mut self, pixmap: &tiny_skia::Pixmap, x: i16, y: i16) -> Result<()> {
        match self {
            Self::Wayland(inner) => inner.draw_at(pixmap, x, y),
            Self::X11(inner) => inner.draw_at(pixmap, x, y),
        }
    }

    fn hide(&mut self) -> Result<()> {
        match self {
            Self::Wayland(inner) => inner.hide(),
            Self::X11(inner) => inner.hide(),
        }
    }

    fn pointer_position(&self) -> Result<(i16, i16)> {
        match self {
            Self::Wayland(inner) => inner.pointer_position(),
            Self::X11(inner) => inner.pointer_position(),
        }
    }

    fn root_size(&self) -> (u16, u16) {
        match self {
            Self::Wayland(inner) => inner.root_size(),
            Self::X11(inner) => inner.root_size(),
        }
    }

    fn active_window_is_fullscreen(&self) -> bool {
        match self {
            Self::Wayland(inner) => inner.active_window_is_fullscreen(),
            Self::X11(inner) => inner.active_window_is_fullscreen(),
        }
    }

    fn active_window_rect(&self) -> Option<(i32, i32, i32, i32)> {
        match self {
            Self::Wayland(inner) => inner.active_window_rect(),
            Self::X11(inner) => inner.active_window_rect(),
        }
    }

    /// Масштаб вывода в точке: на X11 масштабирует сервер, на Wayland рисуем сами.
    fn scale_at(&self, x: i16, y: i16) -> u32 {
        match self {
            Self::Wayland(inner) => inner.scale_at(x, y),
            Self::X11(_) => 1,
        }
    }

    /// Границы вывода под точкой: на Wayland — из протокола, на X11 — xrandr.
    fn bounds_at(&self, x: i16, y: i16) -> Option<(i32, i32, i32, i32)> {
        match self {
            Self::Wayland(inner) => inner.output_bounds_at(x, y),
            Self::X11(_) => None,
        }
    }

    fn kind(&self) -> &'static str {
        match self {
            Self::Wayland(_) => "wayland",
            Self::X11(_) => "x11",
        }
    }
}

/// Как часто перечитывать список раскладок (пользователь мог добавить новую).
const LAYOUTS_REFRESH: Duration = Duration::from_secs(5);

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    log::init(args.iter().any(|a| a == "-v" || a == "--verbose"));

    if args.iter().any(|a| a == "--help" || a == "-h") {
        print_help();
        return Ok(());
    }
    if args.iter().any(|a| a == "--doctor") {
        return doctor();
    }
    if args.iter().any(|a| a == "--print-config") {
        print!("{}", Config::default_yaml());
        return Ok(());
    }
    if args.iter().any(|a| a == "--install-autostart") {
        return install_autostart();
    }
    if args.iter().any(|a| a == "--install-icons") {
        return install_icons();
    }

    if args.iter().any(|a| a == "--watch") {
        return watch(arg_value(&args, "--backend"));
    }
    if args.iter().any(|a| a == "--caret-probe") {
        return caret_probe();
    }
    if args.iter().any(|a| a == "--a11y-listen") {
        return a11y_listen();
    }
    if let Some(text) = arg_value(&args, "--demo") {
        return demo(&text);
    }

    // Один демон на сессию; блокировка снимается при выходе процесса.
    let _guard = InstanceGuard::acquire()?;
    run()
}

fn print_help() {
    println!(
        "layout-indicator {} — индикатор раскладки",
        env!("CARGO_PKG_VERSION")
    );
    println!();
    println!("Использование: layout-indicator [опция]");
    println!();
    println!("  (без опций)          запустить демон");
    println!("  --demo <TEXT>        показать бейдж один раз, например --demo EN");
    println!("  --watch [--backend X] печатать смену раскладки; X = auto|kde|gnome|xkb");
    println!("  --caret-probe        попробовать получить позицию каретки через AT-SPI");
    println!("  --doctor             диагностика окружения");
    println!("  --print-config       напечатать YAML с настройками по умолчанию");
    println!("  --install-autostart  добавить автозапуск в ~/.config/autostart");
    println!("  --install-icons      установить иконки трея в ~/.local/share/icons");
    println!("  -v, --verbose        подробный лог в stderr");
    println!("  --help, -h           эта справка");
    println!();
    println!(
        "Конфигурация: {}",
        Config::path()
            .map(|p| p.display().to_string())
            .unwrap_or_default()
    );
}

fn arg_value(args: &[String], flag: &str) -> Option<String> {
    let idx = args.iter().position(|a| a == flag)?;
    args.get(idx + 1).cloned()
}

/// Всё, что пересоздаётся при изменении конфигурации.
struct Runtime {
    cfg: Config,
    font: ab_glyph::FontVec,
    /// `None` — X11 недоступен (например, GNOME Wayland без Xwayland):
    /// приложение работает без бейджа, но следит за раскладкой и держит трей.
    overlay: Option<Overlay>,
    config_mtime: Option<SystemTime>,
}

impl Runtime {
    fn new() -> Result<Self> {
        let mut cfg = Config::load()?;
        let font = renderer::load_font(&cfg.appearance.font_path)?;
        let overlay = open_overlay(&mut cfg);
        Ok(Self {
            cfg,
            font,
            overlay,
            config_mtime: config_mtime(),
        })
    }

    /// Перечитать конфиг, если файл изменился.
    fn maybe_reload(&mut self) -> Result<()> {
        if !self.cfg.behavior.hot_reload {
            return Ok(());
        }
        let Some(path) = Config::path() else {
            return Ok(());
        };
        let mtime = std::fs::metadata(&path)
            .ok()
            .and_then(|m| m.modified().ok());
        if mtime.is_none() || mtime == self.config_mtime {
            return Ok(());
        }
        self.config_mtime = mtime;

        match Config::load_from(&path) {
            Ok(mut cfg) => {
                let font = renderer::load_font(&cfg.appearance.font_path)?;
                let overlay = open_overlay(&mut cfg);
                self.cfg = cfg;
                self.font = font;
                self.overlay = overlay;
                log::info("конфигурация перезагружена");
            }
            Err(err) => {
                log::info(&format!("конфигурация не применена: {err}"));
                notify::show("Конфигурация не применена", &err.to_string());
            }
        }
        Ok(())
    }
}

fn config_mtime() -> Option<SystemTime> {
    std::fs::metadata(Config::path()?).ok()?.modified().ok()
}

/// Точка привязки бейджа: каретка → активное окно → курсор мыши.
/// Точка привязки бейджа. Цепочка зависит от режима:
/// * `auto`    — каретка из AT-SPI-событий → клик → мышь (без обхода дерева);
/// * `caret`   — запрос каретки (может быть дорогим) → мышь;
/// * `click`   — последний клик → мышь;
/// * `window`  — угол активного окна → мышь;
/// * `pointer` — всегда мышь.
fn resolve_anchor(
    runtime: &Runtime,
    overlay: &Overlay,
    a11y: &mut Option<a11y::A11y>,
    click: &click::ClickState,
    last_caret: Option<(i16, i16)>,
) -> Result<(i16, i16)> {
    use Positioning::*;

    let mode = runtime.cfg.positioning;

    if matches!(mode, Auto | Caret) {
        if let Some(position) = last_caret {
            log::debug(&format!("каретка (из события): {position:?}"));
            return Ok(position);
        }
        if mode == Caret {
            let worker = a11y.get_or_insert_with(a11y::A11y::spawn);
            if let Some(rect) = worker.caret_rect(Duration::from_millis(900)) {
                log::debug(&format!(
                    "каретка: ({}, {}) {}x{}",
                    rect.x, rect.y, rect.w, rect.h
                ));
                return Ok((clamp_i16(rect.x), clamp_i16(rect.y)));
            }
            log::debug("каретка недоступна — откат к курсору мыши");
        }
    }

    // XInput2 видит только X11-окна: под Wayland точка клика недостоверна
    // (нативные окна событий не дают). Движок отключаем целиком.
    if matches!(mode, Auto | Click) && !wayland_session() {
        if let Some(position) = click.recent() {
            log::debug(&format!("точка клика: {position:?}"));
            return Ok(position);
        }
    }

    if mode == Window {
        if let Some((x, y, w, _h)) = overlay.active_window_rect() {
            return Ok((clamp_i16(x + w), clamp_i16(y)));
        }
        log::debug("активное окно неизвестно — откат к курсору мыши");
    }

    // Wayland: позиция указателя приложениям недоступна (Xwayland отдаёт
    // последнюю известную точку, которую нельзя отличить от актуальной).
    // Признак «курсор над X11-окном» тоже негоден: под курсором оказывается
    // наше же окно бейджа. Поэтому в auto — по центру сверху.
    if wayland_session() && matches!(mode, Auto) {
        // Геометрия активного окна приходит из KWin-скрипта: бейдж появляется
        // на том мониторе, где окно, — у его верхней кромки.
        if let Some((x, y, width, _height)) = focus_kwin::active_window_rect() {
            log::debug(&format!("Wayland: активное окно {x},{y} {width}px"));
            return Ok((clamp_i16(x + width / 2), clamp_i16(y + 48)));
        }
        log::debug("Wayland: указатель недоступен — бейдж по центру сверху");
        return Ok(top_center_anchor(&runtime.cfg, overlay));
    }

    overlay.pointer_position().or_else(|err| {
        log::debug(&format!("{err}: привязка к верху по центру"));
        Ok(top_center_anchor(&runtime.cfg, overlay))
    })
}

/// Точка привязки, при которой бейдж окажется **по центру** сверху.
///
/// Учитываем смещение `offset` и ширину бейджа: `position_for` прибавит `dx`,
/// поэтому из центра вычитаем и половину ширины, и `dx`.
fn top_center_anchor(cfg: &Config, overlay: &Overlay) -> (i16, i16) {
    let (screen_w, _) = overlay.root_size();
    let width = cfg.appearance.width as i32;
    let dx = i32::from(cfg.offset.dx);
    let dy = i32::from(cfg.offset.dy);
    let x = (i32::from(screen_w) - width) / 2 - dx;
    (clamp_i16(x), clamp_i16(80 - dy))
}

/// Запущены ли мы в Wayland-сессии (нативной или через Xwayland).
fn wayland_session() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some()
}

/// Относится ли запомненная каретка к текущему активному окну.
///
/// X11: каретка должна лежать внутри прямоугольника активного окна.
/// Wayland: сравниваем геометрию окна на момент записи каретки с текущей
/// (позиция каретки там относительно окна, поэтому проверять вхождение нельзя).
fn caret_matches_window(
    point: Option<(i16, i16)>,
    caret_window: Option<(i32, i32, i32, i32)>,
    overlay: &Overlay,
) -> bool {
    let Some(point) = point else {
        return false;
    };
    if let Some((x, y, w, h)) = overlay.active_window_rect() {
        let (px, py) = (i32::from(point.0), i32::from(point.1));
        return px >= x && px <= x + w && py >= y && py <= y + h;
    }
    match (caret_window, focus_kwin::active_window_rect()) {
        (Some(recorded), Some(current)) => recorded == current,
        _ => true,
    }
}

/// Экранная точка каретки.
///
/// Под Wayland приложение не знает своего положения на экране, поэтому AT-SPI
/// отдаёт координаты каретки **относительно окна**. Прибавляем позицию активного
/// окна, которую на KDE сообщает KWin-скрипт. На X11 координаты уже экранные.
fn caret_point(rect: a11y::Rect) -> (i16, i16) {
    let (mut x, mut y) = (rect.x, rect.y);
    if wayland_session() {
        if let Some((window_x, window_y, _width, _height)) = focus_kwin::active_window_rect() {
            x += window_x;
            y += window_y;
        }
    }
    (clamp_i16(x), clamp_i16(y))
}

fn clamp_i16(value: i32) -> i16 {
    value.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16
}

/// Диагностика шины AT-SPI (`--a11y-listen`): 10 секунд печатает события.
///
/// Если при клике в текстовое поле ничего не печатается — AT-SPI в сессии
/// не доставляет события (выключена accessibility или демон не работает).
fn a11y_listen() -> Result<()> {
    log::init(true);
    println!("слушаю AT-SPI 10 секунд — кликните в текстовое поле…");
    let (tx, rx) = mpsc::channel();
    a11y::spawn_focus_listener(tx, true);
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut seen = 0usize;
    while Instant::now() < deadline {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(a11y::FocusEvent::Field(rect, app)) => {
                seen += 1;
                println!("фокус поля [{app}]: каретка ({}, {})", rect.x, rect.y);
            }
            Ok(a11y::FocusEvent::Caret(rect, _)) => {
                seen += 1;
                println!("каретка сдвинулась: ({}, {})", rect.x, rect.y);
            }
            Ok(a11y::FocusEvent::NoCaret(app)) => {
                println!("фокус вне текста [{app}]");
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    if seen == 0 {
        println!(
            "событий не было: проверьте accessibility (org.a11y.Status.IsEnabled) \
             и работу at-spi2-registryd — см. README"
        );
    }
    Ok(())
}

/// Проверка получения позиции каретки (`--caret-probe`).
fn caret_probe() -> Result<()> {
    // Диагностический режим — всегда подробно.
    log::init(true);
    let worker = a11y::A11y::spawn();
    match worker.caret_rect(Duration::from_secs(2)) {
        Some(rect) => println!("каретка: ({}, {}) {}x{}", rect.x, rect.y, rect.w, rect.h),
        None => println!(
            "каретка недоступна: a11y выключена, нет текстового поля \
             или приложение не перезапущено после включения a11y"
        ),
    }
    Ok(())
}

/// Общее состояние, нужное для показа бейджа.
struct BadgeContext<'a> {
    runtime: &'a Runtime,
    a11y: &'a mut Option<a11y::A11y>,
    tray: &'a tray::TrayState,
    codes: &'a [String],
    position: &'a mut (i16, i16),
    click: &'a click::ClickState,
    last_caret: Option<(i16, i16)>,
    /// Геометрия окна, к которому относилась каретка (для проверки актуальности).
    caret_window: Option<(i32, i32, i32, i32)>,
}

/// Показать бейдж с учётом подавления и пересчёта позиции.
fn show_badge(
    ctx: &mut BadgeContext<'_>,
    presenter: &mut Presenter,
    group: u8,
    anchor_override: Option<(i16, i16)>,
    reposition: bool,
) -> Result<()> {
    if ctx.tray.is_paused() {
        log::debug("показ отключён из трея");
        return Ok(());
    }
    let Some(overlay) = ctx.runtime.overlay.as_ref() else {
        log::debug("бейдж недоступен: нет X11");
        return Ok(());
    };
    // X11 — по `_NET_WM_STATE`, KDE (в т.ч. Wayland) — по данным KWin-скрипта.
    let fullscreen = overlay.active_window_is_fullscreen() || focus_kwin::active_fullscreen();
    if ctx.runtime.cfg.behavior.suppress_fullscreen && fullscreen {
        log::debug("показ подавлен: активно полноэкранное окно");
        return Ok(());
    }
    // Позицию пересчитываем на первом кадре и при смене окна/поля —
    // иначе бейдж остаётся там, где было предыдущее окно.
    if presenter.is_hidden() || reposition {
        let monitors = screen::monitors();
        let anchor = match anchor_override {
            Some(anchor) => anchor,
            None => {
                // Каретка действительна, только если активное окно то же, в котором
                // она была записана: иначе это «каретка из прошлого окна».
                let mut caret = if caret_matches_window(ctx.last_caret, ctx.caret_window, overlay) {
                    if let Some(point) = ctx.last_caret {
                        log::debug(&format!("каретка принята: {point:?}"));
                    }
                    ctx.last_caret
                } else {
                    log::debug(&format!(
                        "каретка отклонена: {:?} вне активного окна {:?}",
                        ctx.last_caret,
                        overlay.active_window_rect()
                    ));
                    None
                };
                // События AT-SPI могут не доходить — спрашиваем каретку напрямую
                // у последнего текстового объекта (быстро, без обхода дерева).
                if caret.is_none() && a11y::has_last_text() {
                    let worker = ctx.a11y.get_or_insert_with(a11y::A11y::spawn);
                    if let Some(rect) = worker.caret_now(Duration::from_millis(200)) {
                        let point = caret_point(rect);
                        if caret_matches_window(Some(point), ctx.caret_window, overlay) {
                            log::debug(&format!("каретка (по запросу): {point:?}"));
                            caret = Some(point);
                        }
                    }
                }
                resolve_anchor(ctx.runtime, overlay, ctx.a11y, ctx.click, caret)?
            }
        };
        *ctx.position = position_for(&ctx.runtime.cfg, anchor, overlay, &monitors);
    }
    let code = layout::code_for(group, ctx.codes);
    log::debug(&format!(
        "показ: группа {group} -> {code} в ({}, {})",
        ctx.position.0, ctx.position.1
    ));
    ctx.tray.set_layout(&code);
    presenter.show(code);
    Ok(())
}

/// Создать оверлей: сначала нативный Wayland (layer-shell), затем X11/Xwayland.
///
/// Если не удалось ни то, ни другое (GNOME Wayland без Xwayland), приложение
/// продолжает работать: раскладка определяется, трей живёт, бейдж не показывается.
///
/// Принудительный выбор для отладки: `LAYOUT_INDICATOR_OVERLAY=x11|wayland`.
fn open_overlay(cfg: &mut Config) -> Option<Overlay> {
    let forced = std::env::var("LAYOUT_INDICATOR_OVERLAY").ok();
    let in_wayland = wayland_session();

    let try_wayland = match forced.as_deref() {
        Some("wayland") => true,
        Some("x11") => false,
        _ => in_wayland,
    };

    if try_wayland {
        match WaylandOverlay::new(cfg.appearance.width, cfg.appearance.height) {
            Ok(overlay) => {
                log::info("бейдж: нативный Wayland (layer-shell)");
                // На Wayland композитор есть всегда — прозрачность работает.
                apply_environment(cfg, true);
                return Some(Overlay::Wayland(Box::new(overlay)));
            }
            Err(err) => log::info(&format!("нативный Wayland недоступен: {err}")),
        }
    }

    match X11Overlay::new(cfg.appearance.width, cfg.appearance.height) {
        Ok(overlay) => {
            if in_wayland {
                log::info("бейдж: X11 через Xwayland");
            } else {
                log::info("бейдж: X11");
            }
            apply_environment(cfg, overlay.compositor_present());
            Some(Overlay::X11(Box::new(overlay)))
        }
        Err(err) => {
            log::info(&format!("бейдж недоступен: нет X11 ({err})"));
            notify::show(
                "Бейдж недоступен",
                "Нет ни layer-shell, ни X11-сервера (Xwayland не запущен). Раскладка определяется, индикатор не показывается.",
            );
            None
        }
    }
}

/// Подстроить конфигурацию под окружение.
fn apply_environment(cfg: &mut Config, compositor: bool) {
    // Без композитора альфа-канал не смешивается — рисуем непрозрачно.
    if !compositor {
        log::debug("композитор не найден: прозрачность отключена");
        cfg.appearance.background_alpha = 1.0;
    }
}

/// События, приходящие в главный цикл.
enum Signal {
    /// Сменилась раскладка (новый индекс группы).
    Layout(u8),
    /// Сменилось активное окно (для `show_on_focus`).
    Focus,
    /// Текстовое поле получило фокус (AT-SPI): позиция каретки и приложение.
    FieldFocus(a11y::Rect, String),
    /// Каретка сдвинулась внутри активного поля (AT-SPI `text-caret-moved`).
    CaretMoved(a11y::Rect, String),
    /// Фокус в не-текстовом месте (приложение — второй элемент).
    CaretLost(String),
}

/// Демон: следит за раскладкой и показывает бейдж.
fn run() -> Result<()> {
    let mut runtime = Runtime::new()?;
    let codes_source = backend::detect_codes_source();
    let mut codes = backend::layout_codes_for(codes_source);
    log::info(&format!("раскладки: {codes:?}"));

    // Текущая группа нужна и для показа по фокусу окна.
    let mut last_group = backend::open(BackendKind::Auto)
        .and_then(|backend| backend.current_group())
        .unwrap_or(0);

    let polling_ms = runtime.cfg.backend.polling_ms;
    let backend_kind = runtime.cfg.backend.kind;
    let (tx, rx) = mpsc::channel::<Result<Signal>>();

    // События смены раскладки.
    let layout_tx = tx.clone();
    thread::spawn(move || backend_thread(layout_tx, backend_kind, polling_ms));

    // Смена активного окна — только для показа по фокусу.
    // KDE: через KWin-скрипт (работает и на Wayland), прочие — через X11.
    // Принудительный выбор для отладки: LAYOUT_INDICATOR_FOCUS=kwin|x11.
    let focus_tx = tx.clone();
    thread::spawn(move || {
        let (inner_tx, inner_rx) = mpsc::channel();
        let forced = std::env::var("LAYOUT_INDICATOR_FOCUS").ok();
        let use_kwin = match forced.as_deref() {
            Some("kwin") => true,
            Some("x11") => false,
            _ => wayland_session() && focus_kwin::available(),
        };

        if use_kwin {
            log::info("фокус: источник — KWin-скрипт (D-Bus)");
            if !focus_kwin::spawn(inner_tx.clone()) {
                log::info("фокус: KWin-поток не запустился");
            }
        } else {
            log::debug("фокус: источник — X11 _NET_ACTIVE_WINDOW");
            thread::spawn(move || {
                if let Err(err) = focus::watch(inner_tx) {
                    log::debug(&format!("слежение за фокусом остановлено: {err}"));
                }
            });
        }

        while inner_rx.recv().is_ok() {
            if focus_tx.send(Ok(Signal::Focus)).is_err() {
                break;
            }
        }
    });
    // Фокус элемента через AT-SPI — ловит клик по полю в уже активном окне.
    // Если accessibility отключена в конфиге, не подключаемся вовсе.
    if !runtime.cfg.behavior.use_a11y {
        log::info("a11y: выключена конфигом (behavior.use_a11y: false)");
    } else {
        let field_tx = tx.clone();
        let deep_search = runtime.cfg.behavior.deep_search;
        thread::spawn(move || {
            let (inner_tx, inner_rx) = mpsc::channel();
            a11y::spawn_focus_listener(inner_tx, deep_search);
            while let Ok(event) = inner_rx.recv() {
                let signal = match event {
                    a11y::FocusEvent::Field(rect, app) => Signal::FieldFocus(rect, app),
                    a11y::FocusEvent::Caret(rect, app) => Signal::CaretMoved(rect, app),
                    a11y::FocusEvent::NoCaret(app) => Signal::CaretLost(app),
                };
                if field_tx.send(Ok(signal)).is_err() {
                    break;
                }
            }
        });
    }

    drop(tx);
    let mut presenter = Presenter::new(&runtime.cfg);
    let mut position = (0i16, 0i16);
    // AT-SPI-воркер создаётся только если он реально нужен.
    let mut a11y: Option<a11y::A11y> = None;
    // Точка последнего клика — «простой» движок позиционирования.
    // Под Wayland он неприменим: XInput2 даёт события только для X11-окон.
    let click_state = click::ClickState::new();
    if wayland_session() {
        log::info("клики: движок недоступен под Wayland (XInput2 не видит нативные окна)");
        if runtime.cfg.positioning == Positioning::Click {
            log::info("позиционирование: click недоступен — используется центр сверху");
        }
    } else {
        let state = std::sync::Arc::clone(&click_state);
        thread::spawn(move || {
            if let Err(err) = click::watch(state) {
                log::debug(&format!("слежение за кликами остановлено: {err}"));
            }
        });
    }
    // Последняя известная каретка (из AT-SPI-событий) — для режима auto.
    let mut last_caret: Option<(i16, i16)> = None;
    // Окно, к которому относилась каретка.
    let mut last_caret_window: Option<(i32, i32, i32, i32)> = None;
    // Трей необязателен: без StatusNotifierWatcher демон работает как обычно.
    let tray_state = tray::TrayState::new();
    let _tray = tray::spawn(&tray_state);
    let mut layouts_refreshed = Instant::now();
    let mut strict_warned = false;

    loop {
        match rx.recv_timeout(presenter.frame_delay()) {
            Ok(Ok(Signal::Layout(group))) => {
                last_group = group;
                if layouts_refreshed.elapsed() > LAYOUTS_REFRESH {
                    codes = backend::layout_codes_for(codes_source);
                    layouts_refreshed = Instant::now();
                }
                let mut ctx = BadgeContext {
                    runtime: &runtime,
                    a11y: &mut a11y,
                    tray: &tray_state,
                    codes: &codes,
                    position: &mut position,
                    click: click_state.as_ref(),
                    last_caret,
                    caret_window: last_caret_window,
                };
                show_badge(&mut ctx, &mut presenter, group, None, false)?;
            }
            Ok(Ok(Signal::Focus)) => {
                log::debug("фокус: сменилось активное окно");
                if runtime.cfg.behavior.show_on_focus {
                    let allowed = if runtime.cfg.behavior.focus_requires_text_field {
                        let worker = a11y.get_or_insert_with(a11y::A11y::spawn);
                        worker.caret_rect(Duration::from_millis(900)).is_some()
                    } else {
                        true
                    };

                    if allowed {
                        let mut ctx = BadgeContext {
                            runtime: &runtime,
                            a11y: &mut a11y,
                            tray: &tray_state,
                            codes: &codes,
                            position: &mut position,
                            click: click_state.as_ref(),
                            last_caret,
                            caret_window: last_caret_window,
                        };
                        show_badge(&mut ctx, &mut presenter, last_group, None, true)?;
                    } else {
                        log::debug("фокус: текстового поля нет, показ пропущен");
                        if !strict_warned {
                            strict_warned = true;
                            log::info(
                                "show_on_focus: текстовое поле не определяется. \
                                 Скорее всего выключена accessibility — \
                                 см. README, раздел «Позиция каретки»",
                            );
                        }
                    }
                }
            }
            Ok(Ok(Signal::CaretLost(_app))) => {
                // Каретку не стираем: она пригодится, если вернуться в то же окно.
                // Актуальность проверяется при показе — по попаданию в активное окно.
            }
            Ok(Ok(Signal::CaretMoved(rect, _app))) => {
                // Только запоминаем позицию: показ запускается сменой раскладки
                // или фокусом поля, а не каждым движением каретки.
                last_caret = Some(caret_point(rect));
                last_caret_window = focus_kwin::active_window_rect();
                log::debug(&format!("каретка сдвинулась: ({}, {})", rect.x, rect.y));
            }
            Ok(Ok(Signal::FieldFocus(rect, _app))) => {
                log::debug(&format!(
                    "фокус поля: каретка ({}, {}), показ {}",
                    rect.x,
                    rect.y,
                    if runtime.cfg.behavior.show_on_focus {
                        "включён"
                    } else {
                        "выключен"
                    }
                ));
                if runtime.cfg.behavior.show_on_focus {
                    let caret = caret_point(rect);
                    last_caret = Some(caret);
                    last_caret_window = focus_kwin::active_window_rect();
                    let anchor = if matches!(
                        runtime.cfg.positioning,
                        Positioning::Caret | Positioning::Auto
                    ) {
                        Some(caret)
                    } else {
                        None
                    };
                    log::debug(&format!("фокус поля: каретка ({}, {})", rect.x, rect.y));

                    let mut ctx = BadgeContext {
                        runtime: &runtime,
                        a11y: &mut a11y,
                        tray: &tray_state,
                        codes: &codes,
                        position: &mut position,
                        click: click_state.as_ref(),
                        last_caret,
                        caret_window: last_caret_window,
                    };
                    show_badge(&mut ctx, &mut presenter, last_group, anchor, true)?;
                }
            }
            Ok(Err(err)) => {
                notify::show("Layout Indicator: ошибка", &err.to_string());
                return Err(err);
            }
            Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {
                runtime.maybe_reload()?;
            }
        }

        if tray_state.should_quit() {
            log::info("выход по команде из трея");
            break;
        }

        match presenter.tick() {
            Some(opacity) => {
                if let Some(overlay) = runtime.overlay.as_mut() {
                    let layers = presenter.layers();
                    let refs: Vec<Layer<'_>> =
                        layers.iter().map(|(t, a)| Layer::new(t, *a)).collect();
                    let style = runtime
                        .cfg
                        .appearance
                        .scaled(overlay.scale_at(position.0, position.1) as f32);
                    let pixmap = render_badge(&style, &runtime.font, &refs, opacity)
                        .context("не удалось отрисовать бейдж")?;
                    overlay.draw_at(&pixmap, position.0, position.1)?;
                }
            }
            None => {
                if let Some(overlay) = runtime.overlay.as_mut() {
                    overlay.hide()?;
                }
            }
        }
    }

    // Убираем за собой KWin-скрипт, чтобы он не стучался в мёртвый сервис.
    focus_kwin::unload();

    Ok(())
}

fn backend_thread(tx: mpsc::Sender<Result<Signal>>, kind: BackendKind, polling_ms: Option<u64>) {
    let mut backend = match backend::open(kind) {
        Ok(backend) => backend,
        Err(err) => {
            let _ = tx.send(Err(err));
            return;
        }
    };

    // Резервный режим: опрос вместо событий (экзотические X-серверы).
    if let Some(ms) = polling_ms {
        log::debug(&format!("режим опроса каждые {ms} мс"));
        let mut last = backend.current_group().ok();
        loop {
            thread::sleep(Duration::from_millis(ms));
            match backend.current_group() {
                Ok(group) => {
                    if Some(group) != last {
                        last = Some(group);
                        if tx.send(Ok(Signal::Layout(group))).is_err() {
                            break;
                        }
                    }
                }
                Err(err) => {
                    let _ = tx.send(Err(err));
                    break;
                }
            }
        }
        return;
    }

    loop {
        match backend.next_change() {
            Ok(group) => {
                if tx.send(Ok(Signal::Layout(group))).is_err() {
                    break;
                }
            }
            Err(err) => {
                let _ = tx.send(Err(err));
                break;
            }
        }
    }
}

/// Однократный показ бейджа — для проверки внешнего вида.
fn demo(text: &str) -> Result<()> {
    let mut cfg = Config::load()?;
    let font = renderer::load_font(&cfg.appearance.font_path)?;
    let mut overlay = open_overlay(&mut cfg).context("нет ни layer-shell, ни X11-сервера")?;

    let anchor = overlay.pointer_position().unwrap_or_else(|_| {
        let (w, _) = overlay.root_size();
        (clamp_i16(i32::from(w) / 2), 80)
    });
    let position = position_for(&cfg, anchor, &overlay, &screen::monitors());
    println!(
        "бейдж ({}) в ({}, {})",
        overlay.kind(),
        position.0,
        position.1
    );

    let mut presenter = Presenter::new(&cfg);
    presenter.show(text.to_string());

    loop {
        match presenter.tick() {
            Some(opacity) => {
                let layers = presenter.layers();
                let refs: Vec<Layer<'_>> = layers.iter().map(|(t, a)| Layer::new(t, *a)).collect();
                let style = cfg
                    .appearance
                    .scaled(overlay.scale_at(position.0, position.1) as f32);
                let pixmap = render_badge(&style, &font, &refs, opacity)
                    .context("не удалось отрисовать бейдж")?;
                overlay.draw_at(&pixmap, position.0, position.1)?;
                thread::sleep(presenter.frame_delay());
            }
            None => {
                overlay.hide()?;
                return Ok(());
            }
        }
    }
}

/// Отладочный режим: печатает каждое переключение раскладки.
fn watch(backend_override: Option<String>) -> Result<()> {
    // Конфиг уважаем; флаг `--backend` позволяет принудительно выбрать движок.
    let cfg = Config::load()?;
    let kind = match backend_override.as_deref() {
        Some("kde") => BackendKind::Kde,
        Some("gnome") => BackendKind::Gnome,
        Some("xkb") => BackendKind::Xkb,
        _ => cfg.backend.kind,
    };
    let mut backend = backend::open(kind)?;
    let codes = backend::layout_codes();

    println!("раскладки: {:?}", codes);
    let group = backend.current_group()?;
    println!(
        "старт: группа {} ({})",
        group,
        layout::code_for(group, &codes)
    );

    loop {
        let group = backend.next_change()?;
        println!("-> группа {} ({})", group, layout::code_for(group, &codes));
    }
}

/// Позиция бейджа относительно точки привязки с учётом границ монитора.
fn position_for(
    cfg: &Config,
    anchor: (i16, i16),
    overlay: &Overlay,
    monitors: &[Monitor],
) -> (i16, i16) {
    let w = cfg.appearance.width as i32;
    let h = cfg.appearance.height as i32;
    let (px, py) = (i32::from(anchor.0), i32::from(anchor.1));

    // Границы: монитор под точкой привязки, иначе весь корневой экран.
    let bounds = overlay
        .bounds_at(anchor.0, anchor.1)
        .or_else(|| screen::monitor_at(monitors, px, py).map(|m| (m.x, m.y, m.right(), m.bottom())))
        .unwrap_or_else(|| {
            let (sw, sh) = overlay.root_size();
            (0, 0, i32::from(sw), i32::from(sh))
        });
    let (left, top, right, bottom) = bounds;

    let mut x = px + i32::from(cfg.offset.dx);
    let mut y = py + i32::from(cfg.offset.dy);

    // Не влезает справа — показываем слева.
    if x + w > right {
        x = px - w - i32::from(cfg.offset.dx);
    }
    // Не влезает сверху — показываем снизу.
    if y < top {
        y = py + 24;
    }

    x = x.clamp(left, (right - w).max(left));
    y = y.clamp(top, (bottom - h).max(top));
    (x as i16, y as i16)
}

/// Диагностика окружения.
fn doctor() -> Result<()> {
    println!(
        "layout-indicator {} — диагностика",
        env!("CARGO_PKG_VERSION")
    );
    for key in [
        "DISPLAY",
        "XDG_SESSION_TYPE",
        "XDG_CURRENT_DESKTOP",
        "KDE_SESSION_VERSION",
    ] {
        println!(
            "{key}: {}",
            std::env::var(key).unwrap_or_else(|_| "—".into())
        );
    }

    if std::env::var("XDG_SESSION_TYPE").as_deref() == Ok("wayland") {
        println!("сессия Wayland: бейдж — через layer-shell (KDE/sway) или Xwayland (GNOME)");
    }

    let cfg = Config::load()?;
    match Config::path() {
        Some(path) if path.exists() => println!("конфиг: {} (найден)", path.display()),
        Some(path) => println!("конфиг: {} (нет, используются дефолты)", path.display()),
        None => println!("конфиг: не удалось определить каталог"),
    }
    println!(
        "шрифт: {} ({})",
        cfg.appearance.font_path.display(),
        if cfg.appearance.font_path.exists() {
            "найден"
        } else {
            "НЕ НАЙДЕН"
        }
    );

    let monitors = screen::monitors();
    println!("мониторы: {}", monitors.len());
    for m in &monitors {
        println!("  {}x{}+{}+{}", m.w, m.h, m.x, m.y);
    }

    let codes = layout::layout_codes();
    println!("раскладки: {codes:?}");

    match WaylandOverlay::new(cfg.appearance.width, cfg.appearance.height) {
        Ok(overlay) => {
            let (w, h) = overlay.root_size();
            println!("Wayland layer-shell: ок, вывод {w}x{h}");
        }
        Err(err) => println!("Wayland layer-shell: нет — {err}"),
    }

    match X11Overlay::new(cfg.appearance.width, cfg.appearance.height) {
        Ok(overlay) => {
            let (w, h) = overlay.root_size();
            println!("X11: ок, корневое окно {w}x{h}");
            println!(
                "композитор: {}",
                if overlay.compositor_present() {
                    "есть"
                } else {
                    "НЕТ (прозрачность не будет работать)"
                }
            );
            println!(
                "активное окно fullscreen: {}",
                overlay.active_window_is_fullscreen()
            );
        }
        Err(err) => println!("X11: ОШИБКА — {err}"),
    }

    match backend::open(BackendKind::Auto) {
        Ok(backend) => match backend.current_group() {
            Ok(group) => println!("XKB: ок, текущая группа {group}"),
            Err(err) => println!("XKB: ошибка чтения группы — {err}"),
        },
        Err(err) => println!("XKB: ОШИБКА — {err}"),
    }

    println!(
        "тема: {:?} (режим {:?})",
        theme::resolve(cfg.appearance.theme),
        cfg.appearance.theme
    );
    println!("позиционирование: {:?}", cfg.positioning);

    let worker = a11y::A11y::spawn();
    match worker.caret_rect(Duration::from_millis(900)) {
        Some(rect) => println!(
            "каретка (AT-SPI): ({}, {}) {}x{}",
            rect.x, rect.y, rect.w, rect.h
        ),
        None => println!("каретка (AT-SPI): недоступна"),
    }

    Ok(())
}

/// Поставить иконки трея в hicolor-тему текущего пользователя.
fn install_icons() -> Result<()> {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .context("не удалось определить каталог данных")?
        .join("icons/hicolor");

    for (size, png) in tray::ICONS {
        let dir = base.join(format!("{size}x{size}/apps"));
        std::fs::create_dir_all(&dir).with_context(|| format!("создание {}", dir.display()))?;
        std::fs::write(dir.join("layout-indicator.png"), png)
            .with_context(|| format!("запись иконки {size}px"))?;
    }

    println!("иконки установлены в {}", base.display());
    Ok(())
}

/// Записать `.desktop` в `~/.config/autostart` и поставить иконки трея.
fn install_autostart() -> Result<()> {
    install_icons()?;
    let exe = std::env::current_exe().context("не удалось определить путь к бинарнику")?;
    let dir = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .context("не удалось определить каталог конфигурации")?
        .join("autostart");

    std::fs::create_dir_all(&dir).context("создание каталога autostart")?;
    let path = dir.join("layout-indicator.desktop");
    let body = format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=Layout Indicator\n\
         Comment=Индикатор раскладки клавиатуры\n\
         Exec={}\n\
         Terminal=false\n\
         X-GNOME-Autostart-enabled=true\n",
        exe.display()
    );
    std::fs::write(&path, body).context("запись .desktop")?;
    println!("создан {}", path.display());
    Ok(())
}
