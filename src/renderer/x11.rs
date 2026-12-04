//! X11-оверлей: ARGB-окно с `override_redirect` и пустой область ввода.
//!
//! Механика проверена в спайке (`spike/overlay.c`): окно видно поверх других,
//! клики проходят сквозь, WM его не видит.

use anyhow::{Context, Result};
use tiny_skia::Pixmap;
use x11rb::connection::Connection;
use x11rb::protocol::shape::{ConnectionExt as _, SK, SO};
use x11rb::protocol::xproto::{
    AtomEnum, ClipOrdering, ColormapAlloc, ConnectionExt as _, CreateGCAux, CreateWindowAux,
    EventMask, ImageFormat, ImageOrder, VisualClass, Window, WindowClass,
};
use x11rb::rust_connection::RustConnection;

/// Окно-оверлей фиксированного размера.
pub struct X11Overlay {
    conn: RustConnection,
    root: Window,
    screen_num: usize,
    window: Window,
    gc: u32,
    width: u16,
    height: u16,
    lsb_first: bool,
    mapped: bool,
}

impl X11Overlay {
    /// Создать скрытое окно нужного размера.
    pub fn new(width: u32, height: u32) -> Result<Self> {
        let width = u16::try_from(width).context("ширина не влезает в u16")?;
        let height = u16::try_from(height).context("высота не влезает в u16")?;

        let (conn, screen_num) = x11rb::connect(None).context("подключение к X-серверу")?;
        let root = conn.setup().roots[screen_num].root;
        let lsb_first = conn.setup().image_byte_order == ImageOrder::LSB_FIRST;

        // Ищем 32-битный TrueColor-визуал (ARGB).
        let depth = conn.setup().roots[screen_num]
            .allowed_depths
            .iter()
            .find(|d| d.depth == 32)
            .context("X-сервер не предоставляет 32-битный визуал (нет ARGB)")?;
        let visual = depth
            .visuals
            .iter()
            .find(|v| v.class == VisualClass::TRUE_COLOR)
            .context("нет TrueColor-визуала глубины 32")?;

        let colormap = conn.generate_id().context("generate_id colormap")?;
        conn.create_colormap(ColormapAlloc::NONE, colormap, root, visual.visual_id)
            .context("create_colormap")?;

        let window = conn.generate_id().context("generate_id window")?;
        conn.create_window(
            depth.depth,
            window,
            root,
            0,
            0,
            width,
            height,
            0,
            WindowClass::INPUT_OUTPUT,
            visual.visual_id,
            &CreateWindowAux::new()
                .override_redirect(1)
                .background_pixel(0)
                .border_pixel(0)
                .event_mask(EventMask::EXPOSURE)
                .colormap(colormap),
        )
        .context("create_window")?;

        // Пустая область ввода: все клики уходят окну под нами.
        conn.shape_rectangles(
            SO::SET,
            SK::INPUT,
            ClipOrdering::UNSORTED,
            window,
            0,
            0,
            &[],
        )
        .context("shape_rectangles (input)")?;

        let gc = conn.generate_id().context("generate_id gc")?;
        conn.create_gc(gc, window, &CreateGCAux::default())
            .context("create_gc")?;

        // Явно говорим оконному менеджеру, что окно не должно получать фокус
        // и не участвует в переключении окон. Без этого некоторые WM могут
        // активировать его при появлении под курсором — и фокус уходит из
        // текстового поля, куда пользователь печатает.
        set_overlay_hints(&conn, window).context("свойства окна-оверлея")?;

        conn.flush().context("flush")?;

        Ok(Self {
            conn,
            root,
            screen_num,
            window,
            gc,
            width,
            height,
            lsb_first,
            mapped: false,
        })
    }

    /// Показать буфер в точке (`x`, `y`) — координаты левого верхнего угла окна.
    pub fn draw_at(&mut self, pixmap: &Pixmap, x: i16, y: i16) -> Result<()> {
        if pixmap.width() != u32::from(self.width) || pixmap.height() != u32::from(self.height) {
            anyhow::bail!("размер буфера не совпадает с размером окна");
        }
        if !self.mapped {
            self.conn.map_window(self.window).context("map_window")?;
            self.mapped = true;
        }
        self.conn
            .configure_window(
                self.window,
                &x11rb::protocol::xproto::ConfigureWindowAux::new()
                    .x(i32::from(x))
                    .y(i32::from(y)),
            )
            .context("configure_window")?;

        // RGBA (предумноженный) → порядок байт сервера.
        let mut data = pixmap.data().to_vec();
        if self.lsb_first {
            for px in data.chunks_exact_mut(4) {
                px.swap(0, 2); // R,G,B,A -> B,G,R,A
            }
        }

        self.conn
            .put_image(
                ImageFormat::Z_PIXMAP,
                self.window,
                self.gc,
                self.width,
                self.height,
                0,
                0,
                0,
                32,
                &data,
            )
            .context("put_image")?;
        self.conn.flush().context("flush")?;
        Ok(())
    }

    /// Скрыть окно.
    pub fn hide(&mut self) -> Result<()> {
        if self.mapped {
            self.conn
                .unmap_window(self.window)
                .context("unmap_window")?;
            self.conn.flush().context("flush")?;
            self.mapped = false;
        }
        Ok(())
    }

    /// Идентификатор окна (для диагностики).
    pub fn window_id(&self) -> Window {
        self.window
    }

    /// Есть ли композитор (владелец `_NET_WM_CM_S0`). Без него нет прозрачности.
    pub fn compositor_present(&self) -> bool {
        let Ok(cookie) = self.conn.intern_atom(false, b"_NET_WM_CM_S0") else {
            return false;
        };
        let Ok(reply) = cookie.reply() else {
            return false;
        };
        let Ok(cookie) = self.conn.get_selection_owner(reply.atom) else {
            return false;
        };
        let Ok(owner) = cookie.reply() else {
            return false;
        };
        owner.owner != 0
    }

    /// Геометрия активного окна в координатах корневого окна: (x, y, w, h).
    pub fn active_window_rect(&self) -> Option<(i32, i32, i32, i32)> {
        let cookie = self.conn.intern_atom(false, b"_NET_ACTIVE_WINDOW").ok()?;
        let atom = cookie.reply().ok()?.atom;
        let reply = self
            .conn
            .get_property(false, self.root, atom, AtomEnum::WINDOW, 0, 1)
            .ok()?
            .reply()
            .ok()?;
        let window = reply.value32().and_then(|mut it| it.next())?;
        if window == 0 {
            return None;
        }
        let geometry = self.conn.get_geometry(window).ok()?.reply().ok()?;
        // get_geometry отдаёт координаты относительно родителя (у окон с рамкой
        // это WM-фрейм, почти всегда 0,0). Переводим в координаты корня.
        let translated = self
            .conn
            .translate_coordinates(window, self.root, 0, 0)
            .ok()?
            .reply()
            .ok()?;
        Some((
            i32::from(translated.dst_x),
            i32::from(translated.dst_y),
            i32::from(geometry.width),
            i32::from(geometry.height),
        ))
    }

    /// Позиция указателя в координатах корневого окна.
    pub fn pointer_position(&self) -> Result<(i16, i16)> {
        let reply = self
            .conn
            .query_pointer(self.root)
            .context("query_pointer")?
            .reply()
            .context("ответ query_pointer")?;
        Ok((reply.root_x, reply.root_y))
    }

    /// Размер корневого окна (всей области экранов).
    pub fn root_size(&self) -> (u16, u16) {
        let screen = &self.conn.setup().roots[self.screen_num];
        (screen.width_in_pixels, screen.height_in_pixels)
    }

    /// Активное окно развёрнуто на весь экран (`_NET_WM_STATE_FULLSCREEN`).
    ///
    /// Любая ошибка трактуется как «не fullscreen»: подавление показа —
    /// не та функция, ради которой стоит падать.
    pub fn active_window_is_fullscreen(&self) -> bool {
        let intern = |name: &[u8]| -> Option<u32> {
            self.conn
                .intern_atom(false, name)
                .ok()?
                .reply()
                .ok()
                .map(|r| r.atom)
        };

        let Some(active_atom) = intern(b"_NET_ACTIVE_WINDOW") else {
            return false;
        };
        let Some(state_atom) = intern(b"_NET_WM_STATE") else {
            return false;
        };
        let Some(fullscreen_atom) = intern(b"_NET_WM_STATE_FULLSCREEN") else {
            return false;
        };

        let Ok(cookie) =
            self.conn
                .get_property(false, self.root, active_atom, AtomEnum::WINDOW, 0, 1)
        else {
            return false;
        };
        let Ok(reply) = cookie.reply() else {
            return false;
        };
        let Some(window) = reply.value32().and_then(|mut it| it.next()) else {
            return false;
        };
        if window == 0 {
            return false;
        }

        let Ok(cookie) = self
            .conn
            .get_property(false, window, state_atom, AtomEnum::ATOM, 0, 32)
        else {
            return false;
        };
        let Ok(reply) = cookie.reply() else {
            return false;
        };
        let atoms: Vec<u32> = reply.value32().map(|it| it.collect()).unwrap_or_default();
        crate::log::debug(&format!(
            "fullscreen: window=0x{window:x} atoms={atoms:?} fs_atom={fullscreen_atom} type={:?}",
            reply.type_
        ));
        atoms.contains(&fullscreen_atom)
    }
}

/// Подсказки окну: не забирать фокус и не участвовать в списках окон.
///
/// Без них некоторые оконные менеджеры могут активировать оверлей, когда он
/// появляется под курсором, — и фокус уходит из поля, куда печатает пользователь.
fn set_overlay_hints(
    conn: &impl Connection,
    window: x11rb::protocol::xproto::Window,
) -> Result<()> {
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, PropMode};
    use x11rb::wrapper::ConnectionExt as _;

    // WM_HINTS: flags = InputHint|StateHint, input = False, initial_state = Withdrawn.
    let hints: [u32; 9] = [0x3, 0, 0, 0, 0, 0, 0, 0, 0];
    conn.change_property32(
        PropMode::REPLACE,
        window,
        AtomEnum::WM_HINTS,
        AtomEnum::WM_HINTS,
        &hints,
    )?;

    let atom = |name: &[u8]| -> Result<u32> { Ok(conn.intern_atom(false, name)?.reply()?.atom) };

    let type_atom = atom(b"_NET_WM_WINDOW_TYPE")?;
    let notification = atom(b"_NET_WM_WINDOW_TYPE_NOTIFICATION")?;
    conn.change_property32(
        PropMode::REPLACE,
        window,
        type_atom,
        AtomEnum::ATOM,
        &[notification],
    )?;

    let state_atom = atom(b"_NET_WM_STATE")?;
    let above = atom(b"_NET_WM_STATE_ABOVE")?;
    let skip_taskbar = atom(b"_NET_WM_STATE_SKIP_TASKBAR")?;
    let skip_pager = atom(b"_NET_WM_STATE_SKIP_PAGER")?;
    conn.change_property32(
        PropMode::REPLACE,
        window,
        state_atom,
        AtomEnum::ATOM,
        &[above, skip_taskbar, skip_pager],
    )?;

    let user_time = atom(b"_NET_WM_USER_TIME")?;
    conn.change_property32(
        PropMode::REPLACE,
        window,
        user_time,
        AtomEnum::CARDINAL,
        &[0],
    )?;

    Ok(())
}
