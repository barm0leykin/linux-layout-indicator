//! Нативный рендерер Wayland: `zwlr_layer_shell_v1` + `wl_shm`.
//!
//! Зачем: убрать зависимость от Xwayland и получить чёткость на HiDPI.
//! Поддерживается KWin, sway/wlroots. **GNOME layer-shell не реализует** —
//! там остаётся путь через Xwayland.
//!
//! Ограничения первой версии:
//! * позиционирование — относительно одного выбранного вывода (мультимонитор
//!   на Wayland пока не поддержан);
//! * позиция указателя недоступна (протокола нет) — привязка только по каретке.

use std::fs::File;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd};

use anyhow::{Context, Result, bail};
use memmap2::MmapMut;
use tiny_skia::Pixmap;
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer, wl_compositor, wl_output, wl_region, wl_registry, wl_shm, wl_shm_pool, wl_surface,
};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle};
use wayland_protocols_wlr::layer_shell::v1::client::{zwlr_layer_shell_v1, zwlr_layer_surface_v1};

#[derive(Debug, Clone, Copy)]
struct OutputInfo {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    /// Масштаб вывода (1 — обычный, 2 — HiDPI).
    scale: i32,
}

impl Default for OutputInfo {
    fn default() -> Self {
        Self {
            x: 0,
            y: 0,
            width: 0,
            height: 0,
            scale: 1,
        }
    }
}

pub struct WaylandOverlay {
    _connection: Connection,
    queue: EventQueue<State>,
    state: State,
    surface: wl_surface::WlSurface,
    layer: zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
    shm: wl_shm::WlShm,
    buffer: Option<wl_buffer::WlBuffer>,
    _file: Option<File>,
    mmap: Option<MmapMut>,
    width: u32,
    height: u32,
    /// Масштаб вывода: буфер рисуется в `scale` раз крупнее логического размера.
    scale: i32,
    /// Видим ли буфер сейчас (поверхность при этом остаётся смонтированной).
    visible: bool,
}

#[derive(Default)]
struct State {
    outputs: Vec<OutputInfo>,
    configured: bool,
}

impl WaylandOverlay {
    pub fn new(width: u32, height: u32) -> Result<Self> {
        let connection = Connection::connect_to_env().context("нет Wayland-дисплея")?;
        let (globals, mut queue) = registry_queue_init::<State>(&connection)
            .context("инициализация реестра Wayland")?;
        let qh = queue.handle();

        let compositor: wl_compositor::WlCompositor = globals
            .bind(&qh, 4..=6, ())
            .context("wl_compositor недоступен")?;
        let shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ()).context("wl_shm недоступен")?;
        let layer_shell: zwlr_layer_shell_v1::ZwlrLayerShellV1 = globals
            .bind(&qh, 1..=4, ())
            .context("zwlr_layer_shell_v1 не поддерживается композитором")?;

        // Выводы: индекс в state.outputs — это user-data привязки.
        let mut state = State::default();
        let mut output_objects: Vec<wl_output::WlOutput> = Vec::new();
        for global in globals.contents().clone_list() {
            if global.interface == "wl_output" {
                let index = state.outputs.len();
                state.outputs.push(OutputInfo::default());
                let output: wl_output::WlOutput = globals
                    .bind(&qh, 1..=4, index)
                    .context("привязка wl_output")?;
                output_objects.push(output);
            }
        }
        queue.roundtrip(&mut state).context("roundtrip: выводы")?;

        let primary = output_objects.first();
        let scale = state
            .outputs
            .first()
            .map(|o| o.scale)
            .unwrap_or(1)
            .clamp(1, 4);
        let surface = compositor.create_surface(&qh, ());
        surface.set_buffer_scale(scale);

        // Пустая область ввода: клики проходят сквозь.
        let region: wl_region::WlRegion = compositor.create_region(&qh, ());
        surface.set_input_region(Some(&region));
        region.destroy();

        let layer = layer_shell.get_layer_surface(
            &surface,
            primary,
            zwlr_layer_shell_v1::Layer::Overlay,
            "layout-indicator".to_string(),
            &qh,
            (),
        );
        layer.set_anchor(
            zwlr_layer_surface_v1::Anchor::Top | zwlr_layer_surface_v1::Anchor::Left,
        );
        layer.set_size(width, height);
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
        surface.commit();

        // Ждём configure — без него нельзя приложить буфер.
        for _ in 0..10 {
            if state.configured {
                break;
            }
            queue
                .roundtrip(&mut state)
                .context("roundtrip: configure")?;
        }
        if !state.configured {
            bail!("композитор не прислал configure для layer-surface");
        }

        Ok(Self {
            _connection: connection,
            queue,
            state,
            surface,
            layer,
            shm,
            buffer: None,
            _file: None,
            mmap: None,
            width,
            height,
            scale,
            visible: false,
        })
    }

    /// Показать буфер в точке экрана (`x`, `y`).
    ///
    /// Логический размер поверхности — `width`×`height`, буфер — в `scale` раз
    /// крупнее (HiDPI).
    pub fn draw_at(&mut self, pixmap: &Pixmap, x: i16, y: i16) -> Result<()> {
        let (bw, bh) = self.buffer_size();
        if pixmap.width() != bw || pixmap.height() != bh {
            bail!("размер буфера не совпадает с размером поверхности");
        }
        let output = self.state.outputs.first().copied().unwrap_or_default();

        // Маргины считаются от края вывода (якорь Top|Left).
        let dx = (i32::from(x) - output.x).max(0);
        let dy = (i32::from(y) - output.y).max(0);
        // set_margin(top, right, bottom, left)
        self.layer.set_margin(dy, 0, 0, dx);

        // Читаем и разбираем события. Важно именно `read()`: `dispatch_pending`
        // обрабатывает только уже прочитанное, и без чтения сокета очередь
        // переполняется — композитор закрывает соединение (Broken pipe).
        self.pump()?;

        self.ensure_buffer()?;
        if let Some(mmap) = self.mmap.as_mut() {
            // tiny-skia: premultiplied RGBA; Wayland ARGB8888 на LE — BGRA.
            let src = pixmap.data();
            for (dst, px) in mmap.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
                dst[0] = px[2];
                dst[1] = px[1];
                dst[2] = px[0];
                dst[3] = px[3];
            }
        }

        if let Some(buffer) = &self.buffer {
            self.surface.attach(Some(buffer), 0, 0);
            self.surface.damage_buffer(0, 0, bw as i32, bh as i32);
            self.surface.commit();
            self.visible = true;
        }
        if let Err(err) = self.queue.flush() {
            // Если композитор закрыл соединение с ошибкой протокола, сообщение
            // лежит в очереди на чтение — достанем его для диагностики.
            let pending = self.queue.dispatch_pending(&mut self.state);
            bail!("flush Wayland: {err}; ответ композитора: {pending:?}");
        }
        Ok(())
    }

    /// Скрыть поверхность.
    pub fn hide(&mut self) -> Result<()> {
        self.pump()?;
        if !self.visible {
            return Ok(());
        }
        // Поверхность не размонтируем (`attach(null)`): KWin после этого требует
        // нового `configure` и рвёт соединение с ошибкой «buffer attached prior
        // to the first configure». Заливаем буфер прозрачным — снаружи разницы нет.
        if let Some(mmap) = self.mmap.as_mut() {
            mmap.fill(0);
        }
        if let Some(buffer) = &self.buffer {
            let (bw, bh) = self.buffer_size();
            self.surface.attach(Some(buffer), 0, 0);
            self.surface.damage_buffer(0, 0, bw as i32, bh as i32);
            self.surface.commit();
        }
        self.visible = false;
        self.queue.flush().context("flush Wayland")?;
        Ok(())
    }

    pub fn pointer_position(&self) -> Result<(i16, i16)> {
        bail!("позиция указателя недоступна под Wayland")
    }

    pub fn root_size(&self) -> (u16, u16) {
        let output = self.state.outputs.first().copied().unwrap_or_default();
        (output.width.max(0) as u16, output.height.max(0) as u16)
    }

    pub fn active_window_is_fullscreen(&self) -> bool {
        false
    }

    pub fn active_window_rect(&self) -> Option<(i32, i32, i32, i32)> {
        None
    }

    /// Прочитать доступные события из сокета и разобрать их.
    ///
    /// `read()` не блокирует: если событий нет, вернётся `WouldBlock` — это норма.
    fn pump(&mut self) -> Result<()> {
        if let Some(guard) = self.queue.prepare_read() {
            let _ = guard.read();
        }
        self.queue
            .dispatch_pending(&mut self.state)
            .map_err(|e| anyhow::anyhow!("dispatch Wayland: {e}"))?;
        Ok(())
    }

    /// Размер буфера в физических пикселях.
    fn buffer_size(&self) -> (u32, u32) {
        let scale = self.scale.max(1) as u32;
        (self.width * scale, self.height * scale)
    }

    /// Масштаб вывода (1 — обычный, 2 — HiDPI).
    pub fn scale(&self) -> u32 {
        self.scale.max(1) as u32
    }

    fn ensure_buffer(&mut self) -> Result<()> {
        if self.buffer.is_some() {
            return Ok(());
        }

        let (bw, bh) = self.buffer_size();
        let stride = bw * 4;
        let size = (stride * bh) as usize;

        // memfd: разделяемая память без временных файлов.
        let fd: OwnedFd = unsafe {
            let raw = libc::memfd_create(c"layout-indicator".as_ptr(), libc::MFD_CLOEXEC);
            if raw < 0 {
                bail!("memfd_create не удался");
            }
            OwnedFd::from_raw_fd(raw)
        };
        unsafe {
            if libc::ftruncate(fd.as_raw_fd(), size as libc::off_t) != 0 {
                bail!("ftruncate не удался");
            }
        }

        let file = File::from(fd);
        let mmap = unsafe { MmapMut::map_mut(&file) }.context("mmap shm-буфера")?;

        let qh: QueueHandle<State> = self.queue.handle();
        let pool = self
            .shm
            .create_pool(file.as_fd(), size as i32, &qh, ());
        let buffer = pool.create_buffer(
            0,
            bw as i32,
            bh as i32,
            stride as i32,
            wl_shm::Format::Argb8888,
            &qh,
            (),
        );
        pool.destroy();

        self.buffer = Some(buffer);
        self.mmap = Some(mmap);
        self._file = Some(file);
        Ok(())
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_compositor::WlCompositor, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_compositor::WlCompositor,
        _: wl_compositor::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_shm::WlShm, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_shm::WlShm,
        _: wl_shm::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_shm_pool::WlShmPool, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_shm_pool::WlShmPool,
        _: wl_shm_pool::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_region::WlRegion, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_region::WlRegion,
        _: wl_region::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_surface::WlSurface, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_surface::WlSurface,
        _: wl_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_buffer::WlBuffer, ()> for State {
    fn event(
        _: &mut Self,
        _: &wl_buffer::WlBuffer,
        _: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_output::WlOutput, usize> for State {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let Some(info) = state.outputs.get_mut(*index) {
            match event {
                wl_output::Event::Geometry { x, y, .. } => {
                    info.x = x;
                    info.y = y;
                }
                wl_output::Event::Mode { width, height, .. } => {
                    info.width = width;
                    info.height = height;
                }
                wl_output::Event::Scale { factor } => {
                    info.scale = factor.max(1);
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<zwlr_layer_shell_v1::ZwlrLayerShellV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &zwlr_layer_shell_v1::ZwlrLayerShellV1,
        _: zwlr_layer_shell_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, ()> for State {
    fn event(
        state: &mut Self,
        layer: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure { serial, .. } => {
                layer.ack_configure(serial);
                state.configured = true;
            }
            zwlr_layer_surface_v1::Event::Closed => {}
            _ => {}
        }
    }
}
