//! Нативный рендерер Wayland: `zwlr_layer_shell_v1` + `wl_shm`.
//!
//! Зачем: убрать зависимость от Xwayland и получить чёткость на HiDPI.
//! Поддерживается KWin, sway/wlroots. **GNOME layer-shell не реализует** —
//! там остаётся путь через Xwayland.
//!
//! Поверхность создаётся **для каждого вывода**: бейдж рисуется на том мониторе,
//! в координатах которого оказалась точка привязки (каретка / активное окно).
//!
//! Позиция указателя под Wayland недоступна (протокола нет) — привязка идёт
//! по каретке (AT-SPI) или по геометрии активного окна (KWin-скрипт).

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

impl OutputInfo {
    fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.width && y < self.y + self.height
    }
}

/// Поверхность бейджа на конкретном выводе.
struct OutputSurface {
    surface: wl_surface::WlSurface,
    layer: zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
    buffer: Option<wl_buffer::WlBuffer>,
    _file: Option<File>,
    mmap: Option<MmapMut>,
    /// Композитор прислал configure — можно привязывать буфер.
    configured: bool,
    /// Буфер сейчас непрозрачный (виден).
    visible: bool,
    scale: i32,
    width: u32,
    height: u32,
}

impl OutputSurface {
    fn buffer_size(&self) -> (u32, u32) {
        let scale = self.scale.max(1) as u32;
        (self.width * scale, self.height * scale)
    }
}

pub struct WaylandOverlay {
    _connection: Connection,
    queue: EventQueue<State>,
    state: State,
    shm: wl_shm::WlShm,
    /// По одной поверхности на вывод; индекс совпадает с `state.outputs`.
    surfaces: Vec<OutputSurface>,
    /// На каком выводе бейдж виден сейчас.
    shown_on: Option<usize>,
}

#[derive(Default)]
struct State {
    outputs: Vec<OutputInfo>,
    /// `true` для выводов, приславших configure.
    configured: Vec<bool>,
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

        // Выводы: индекс в state.outputs — user-data привязки.
        let mut state = State::default();
        let mut output_objects: Vec<wl_output::WlOutput> = Vec::new();
        // ВАЖНО: `GlobalList::bind` привязывает первый глобал с таким интерфейсом,
        // а `wl_output` — мультиэкземплярный. Поэтому привязываемся по имени.
        let registry = globals.registry();
        for global in globals.contents().clone_list() {
            if global.interface == "wl_output" {
                let index = state.outputs.len();
                state.outputs.push(OutputInfo::default());
                state.configured.push(false);
                let output: wl_output::WlOutput =
                    registry.bind(global.name, global.version.min(4), &qh, index);
                output_objects.push(output);
            }
        }
        if output_objects.is_empty() {
            bail!("композитор не сообщил ни одного вывода");
        }
        queue.roundtrip(&mut state).context("roundtrip: выводы")?;

        // Поверхность на каждый вывод.
        let mut surfaces = Vec::with_capacity(output_objects.len());
        for (index, output) in output_objects.iter().enumerate() {
            let info = state.outputs[index];
            let scale = info.scale.clamp(1, 4);
            let surface = compositor.create_surface(&qh, index);
            surface.set_buffer_scale(scale);

            // Пустая область ввода: клики проходят сквозь.
            let region: wl_region::WlRegion = compositor.create_region(&qh, ());
            surface.set_input_region(Some(&region));
            region.destroy();

            let layer = layer_shell.get_layer_surface(
                &surface,
                Some(output),
                zwlr_layer_shell_v1::Layer::Overlay,
                "layout-indicator".to_string(),
                &qh,
                index,
            );
            layer.set_anchor(
                zwlr_layer_surface_v1::Anchor::Top | zwlr_layer_surface_v1::Anchor::Left,
            );
            layer.set_size(width, height);
            layer.set_exclusive_zone(-1);
            layer.set_keyboard_interactivity(zwlr_layer_surface_v1::KeyboardInteractivity::None);
            surface.commit();

            surfaces.push(OutputSurface {
                surface,
                layer,
                buffer: None,
                _file: None,
                mmap: None,
                configured: false,
                visible: false,
                scale,
                width,
                height,
            });
        }

        // Ждём configure: без него нельзя приложить буфер.
        for _ in 0..20 {
            if state.configured.iter().all(|ready| *ready) {
                break;
            }
            queue
                .roundtrip(&mut state)
                .context("roundtrip: configure")?;
        }
        for (index, surface) in surfaces.iter_mut().enumerate() {
            surface.configured = state.configured.get(index).copied().unwrap_or(false);
        }
        if !surfaces.iter().any(|surface| surface.configured) {
            bail!("композитор не прислал configure ни для одного вывода");
        }

        // `output_objects` держим в структуре через layer surface (сервер уже знает
        // вывод); прокси можно отпустить, но оставим — это дёшево и безопаснее.
        std::mem::forget(output_objects);

        for (index, output) in state.outputs.iter().enumerate() {
            crate::log::debug(&format!(
                "wayland: вывод {index} = {},{} {}x{} scale={}",
                output.x, output.y, output.width, output.height, output.scale
            ));
        }

        Ok(Self {
            _connection: connection,
            queue,
            state,
            shm,
            surfaces,
            shown_on: None,
        })
    }

    /// Показать буфер в точке экрана (`x`, `y`).
    ///
    /// Логический размер поверхности — `width`×`height`, буфер — в `scale` раз
    /// крупнее (HiDPI). Вывод выбирается по точке.
    pub fn draw_at(&mut self, pixmap: &Pixmap, x: i16, y: i16) -> Result<()> {
        // Читаем и разбираем события. Важно именно `read()`: `dispatch_pending`
        // обрабатывает только уже прочитанное, и без чтения сокета очередь
        // переполняется — композитор закрывает соединение (Broken pipe).
        self.pump()?;

        let index = self.output_index_at(i32::from(x), i32::from(y));
        let info = self.state.outputs[index];

        // Убираем бейдж с предыдущего вывода, чтобы не висел дубль.
        if let Some(previous) = self.shown_on {
            if previous != index {
                self.hide_surface(previous)?;
            }
        }

        let qh = self.queue.handle();
        ensure_buffer(&self.shm, &qh, &mut self.surfaces[index])?;
        let surface = &mut self.surfaces[index];

        let (bw, bh) = surface.buffer_size();
        if pixmap.width() != bw || pixmap.height() != bh {
            bail!("размер буфера не совпадает с размером поверхности");
        }

        // Маргины считаются от края вывода (якорь Top|Left).
        let dx = (i32::from(x) - info.x).max(0);
        let dy = (i32::from(y) - info.y).max(0);
        surface.layer.set_margin(dy, 0, 0, dx);

        if let Some(mmap) = surface.mmap.as_mut() {
            // tiny-skia: premultiplied RGBA; Wayland ARGB8888 на LE — BGRA.
            let src = pixmap.data();
            for (dst, px) in mmap.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
                dst[0] = px[2];
                dst[1] = px[1];
                dst[2] = px[0];
                dst[3] = px[3];
            }
        }
        if let Some(buffer) = &surface.buffer {
            surface.surface.attach(Some(buffer), 0, 0);
            surface
                .surface
                .damage_buffer(0, 0, bw as i32, bh as i32);
            surface.surface.commit();
            surface.visible = true;
        }
        self.shown_on = Some(index);

        self.flush()?;
        Ok(())
    }

    /// Скрыть бейдж.
    pub fn hide(&mut self) -> Result<()> {
        self.pump()?;
        if let Some(index) = self.shown_on.take() {
            self.hide_surface(index)?;
        }
        self.flush()?;
        Ok(())
    }

    /// Спрятать поверхность конкретного вывода.
    ///
    /// Поверхность **не размонтируем** (`attach(null)`): KWin в этом случае
    /// требует нового `configure` перед следующей привязкой буфера и рвёт
    /// соединение с ошибкой «buffer attached prior to the first configure».
    /// Вместо этого заливаем буфер прозрачным — снаружи разницы нет.
    fn hide_surface(&mut self, index: usize) -> Result<()> {
        let Some(surface) = self.surfaces.get_mut(index) else {
            return Ok(());
        };
        if !surface.visible {
            return Ok(());
        }
        if let Some(mmap) = surface.mmap.as_mut() {
            mmap.fill(0);
        }
        if let Some(buffer) = &surface.buffer {
            let (bw, bh) = surface.buffer_size();
            surface.surface.attach(Some(buffer), 0, 0);
            surface
                .surface
                .damage_buffer(0, 0, bw as i32, bh as i32);
            surface.surface.commit();
        }
        surface.visible = false;
        Ok(())
    }

    pub fn pointer_position(&self) -> Result<(i16, i16)> {
        bail!("позиция указателя недоступна под Wayland")
    }

    pub fn root_size(&self) -> (u16, u16) {
        // Виртуальный прямоугольник, покрывающий все выводы.
        let (mut right, mut bottom) = (0, 0);
        for output in &self.state.outputs {
            right = right.max(output.x + output.width);
            bottom = bottom.max(output.y + output.height);
        }
        (right.max(0) as u16, bottom.max(0) as u16)
    }

    /// Границы вывода, в который попадает точка (для клампинга бейджа).
    pub fn output_bounds_at(&self, x: i16, y: i16) -> Option<(i32, i32, i32, i32)> {
        let (x, y) = (i32::from(x), i32::from(y));
        let index = self.output_index_at(x, y);
        self.state
            .outputs
            .get(index)
            .map(|o| (o.x, o.y, o.x + o.width, o.y + o.height))
    }

    /// Масштаб вывода, в который попадает точка.
    pub fn scale_at(&self, x: i16, y: i16) -> u32 {
        let index = self.output_index_at(i32::from(x), i32::from(y));
        self.state
            .outputs
            .get(index)
            .map(|o| o.scale.max(1) as u32)
            .unwrap_or(1)
    }

    /// Полноэкранность на уровне протокола недоступна — данные даёт KWin-скрипт.
    pub fn active_window_is_fullscreen(&self) -> bool {
        false
    }

    /// Геометрия активного окна — из KWin-скрипта, не из оверлея.
    pub fn active_window_rect(&self) -> Option<(i32, i32, i32, i32)> {
        None
    }

    fn output_index_at(&self, x: i32, y: i32) -> usize {
        self.state
            .outputs
            .iter()
            .position(|output| output.contains(x, y))
            .unwrap_or_else(|| {
                // Точка вне всех выводов — берём первый сконфигурированный.
                self.surfaces
                    .iter()
                    .position(|surface| surface.configured)
                    .unwrap_or(0)
            })
    }

    fn flush(&mut self) -> Result<()> {
        if let Err(err) = self.queue.flush() {
            // Если композитор закрыл соединение с ошибкой протокола, сообщение
            // лежит в очереди на чтение — достанем его для диагностики.
            let pending = self.queue.dispatch_pending(&mut self.state);
            bail!("flush Wayland: {err}; ответ композитора: {pending:?}");
        }
        Ok(())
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
}

/// Создать буфер для поверхности (один раз).
fn ensure_buffer(
    shm: &wl_shm::WlShm,
    qh: &QueueHandle<State>,
    surface: &mut OutputSurface,
) -> Result<()> {
    if surface.buffer.is_some() {
        return Ok(());
    }
    let (bw, bh) = surface.buffer_size();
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

    let pool = shm.create_pool(file.as_fd(), size as i32, qh, ());
    let buffer = pool.create_buffer(
        0,
        bw as i32,
        bh as i32,
        stride as i32,
        wl_shm::Format::Argb8888,
        qh,
        (),
    );
    pool.destroy();

    surface.buffer = Some(buffer);
    surface.mmap = Some(mmap);
    surface._file = Some(file);
    Ok(())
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

impl Dispatch<wl_surface::WlSurface, usize> for State {
    fn event(
        _: &mut Self,
        _: &wl_surface::WlSurface,
        _: wl_surface::Event,
        _: &usize,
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

impl Dispatch<zwlr_layer_surface_v1::ZwlrLayerSurfaceV1, usize> for State {
    fn event(
        state: &mut Self,
        layer: &zwlr_layer_surface_v1::ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure { serial, .. } => {
                layer.ack_configure(serial);
                if let Some(flag) = state.configured.get_mut(*index) {
                    *flag = true;
                }
            }
            zwlr_layer_surface_v1::Event::Closed => {}
            _ => {}
        }
    }
}
