# layout-indicator

Всплывающий индикатор текущей раскладки клавиатуры рядом с точкой ввода
при переключении языка. Работает на X11 и **KDE Wayland**; GNOME Wayland — в планах.

**Статус:** MVP для X11 завершён (M1–M2, M4). KDE Wayland поддержан: раскладка
читается через `org.kde.KeyboardLayouts`, бейдж рисуется **нативно** через
`wlr-layer-shell` (Xwayland не нужен). GNOME Wayland — раскладка через `gsettings`,
бейдж через Xwayland, пока он запущен.

## Документация

- [PRD.md](PRD.md) — требования, архитектура, риски
- [tasks.md](tasks.md) — задачи по этапам
- [docs/design.md](docs/design.md) — **сущности, слои и паттерны проектирования**
- [docs/spike-report.md](docs/spike-report.md) — результаты технической разведки

## Требования

- Linux с X11 и **композитором** (KWin, picom, …) — без него бейдж рисуется
  непрозрачным (деградация автоматическая)
- Раскладки, переключаемые на уровне XKB (штатное переключение KDE/GNOME)
- Для шрифта по умолчанию: `fonts-dejavu-core`

### Обязательные настройки системы

Индикатор узнаёт о смене раскладки из системных настроек, поэтому окружение
должно публиковать активную раскладку. Проверка: `layout-indicator --doctor`
(строка «бейдж: …» и работа `--watch`).

**GNOME (включая Wayland)**

| Настройка | Значение | Зачем |
|---|---|---|
| `org.gnome.desktop.input-sources per-window` | `false` | при `true` GNOME хранит раскладку отдельно для каждого окна и **не публикует** активную — индикатор слеп |
| `org.gnome.desktop.wm.keybindings switch-input-source` | например `['<Super>space', '<Alt>Shift_L']` | переключение должно идти через GNOME, тогда обновляется `mru-sources` |
| `org.gnome.desktop.input-sources xkb-options` | **без** `grp:alt_shift_toggle` | на Wayland XKB-опция не обновляет состояние GNOME и ломает определение |

```sh
gsettings set org.gnome.desktop.input-sources per-window false
gsettings set org.gnome.desktop.wm.keybindings switch-input-source "['<Super>space', '<Alt>Shift_L']"
gsettings set org.gnome.desktop.input-sources xkb-options "['grp_led:scroll']"
```

Активная раскладка в GNOME 46 публикуется в `mru-sources`; ключ `current`
при переключении не меняется — это не ошибка.

**KDE Plasma (X11 и Wayland)** — специальных настроек не требуется:
раскладка читается из D-Bus `org.kde.KeyboardLayouts`.

**Клавиатурные сокращения** задаются в системе, а не в приложении: индикатор
показывает то, что уже переключилось. Если сочетание не работает, проверять
надо настройки рабочего стола.

**Позиция каретки (опционально)** — нужна включённая accessibility, см.
раздел «Позиция каретки (AT-SPI)».

## Сборка и запуск

```sh
cargo build --release
./target/release/layout-indicator
```

| Команда | Что делает |
|---|---|
| `layout-indicator` | запустить демон (второй экземпляр не запустится) |
| `layout-indicator --demo EN` | показать бейдж один раз |
| `layout-indicator --watch` | печатать каждое переключение раскладки |
| `layout-indicator --doctor` | диагностика окружения |
| `layout-indicator --caret-probe` | проверить, доступна ли позиция каретки |
| `layout-indicator --print-config` | напечатать YAML с настройками по умолчанию |
| `layout-indicator --install-autostart` | добавить автозапуск в `~/.config/autostart` |
| `layout-indicator -v` | подробный лог в stderr (journald) |
| `layout-indicator --help` | справка |

## Конфигурация

Файл: `~/.config/layout-indicator/config.yaml` (или `$XDG_CONFIG_HOME/layout-indicator/config.yaml`).
Если файла нет — используются значения по умолчанию. Любой ключ можно опустить.
Файл перечитывается на лету (`behavior.hot_reload`).

Полный пример: [config.example.yaml](config.example.yaml).

```yaml
appearance:
  width: 88
  height: 44
  corner_radius: 8.0
  font_path: /usr/share/fonts/truetype/dejavu/DejaVuSans-Bold.ttf
  font_size: 20.0
  theme: auto            # auto | dark | light
  text_color: null       # null — из палитры темы, иначе '#ffffff'
  background_color: null # null — из палитры темы
  border_color: null     # null — из палитры темы (рамка для контраста)
  border_width: 1.0      # px, 0 — без рамки
  background_alpha: 0.88
timing:
  fade_in_ms: 120
  hold_ms: 700
  fade_out_ms: 200
offset:
  dx: 14
  dy: -24
behavior:
  suppress_fullscreen: true
  show_on_focus: false
  focus_requires_text_field: false
  deep_search: true      # полный обход дерева a11y (Qt; первый раз медленно)
  hot_reload: true
backend:
  kind: auto             # auto | kde | xkb
  polling_ms: null       # например 200 — опрос вместо событий
```

### Источники раскладки

| `backend.kind` | Механизм | Где работает |
|---|---|---|
| `auto` (по умолчанию) | KDE D-Bus → GNOME gsettings → XKB | везде, выбор автоматический |
| `kde` | `org.kde.KeyboardLayouts` (`getLayout`, сигнал `layoutChanged`) | KDE X11 **и** KDE Wayland |
| `gnome` | `gsettings`: активная раскладка = первая в `mru-sources`; подписка на `gsettings monitor` | GNOME, включая Wayland |
| `xkb` | `XkbStateNotify` | прочие X11 (i3, Xfce) |

Проверить конкретный движок: `layout-indicator --watch --backend gnome`.

Под GNOME 46 (Ubuntu 24.04) ключ `current` при переключении раскладки **не
обновляется** — актуальное состояние публикуется только в `mru-sources`
(порядок последних источников). Бэкенд читает именно его; `current` оставлен
запасным путём для старых версий.

Если в GNOME включено «Переключать для каждого окна» (`per-window: true`),
активная раскладка не публикуется вообще — индикатор ничего не покажет.
Приложение предупредит об этом уведомлением; отключить: Настройки → Клавиатура.

`theme: auto` определяет тему по `~/.config/kdeglobals` (KDE); если определить
не удалось — используется тёмная палитра.

## Движки позиционирования

`positioning` выбирает, где показывать бейдж. Движки сменные — точка привязки
вычисляется в одном месте (`resolve_anchor`), каждый включается конфигом:

| Значение | Движок | Нужна a11y | Комментарий |
|---|---|---|---|
| `auto` (по умолчанию) | каретка из событий → точка клика → мышь | нет | безопасная цепочка: каретка берётся только из уже пришедших AT-SPI-событий, без обхода дерева |
| `click` | точка последнего левого клика (XInput2) | нет | приблизительно, зато работает в любом приложении — включая Qt и терминалы. **Под Wayland недоступен**: XInput2 видит только X11-окна |
| `caret` | запрос каретки через AT-SPI | **да** | точнее, но может быть дорогим и небезопасным на некоторых сборках Qt (см. предупреждение ниже) |
| `window` | угол активного окна | нет | грубо, но предсказуемо |
| `pointer` | курсор мыши | нет | работает всегда; под Wayland координаты X-указателя могут быть устаревшими |

Под Wayland режим `auto` не использует ни указатель, ни клик: GNOME/Wayland не
отдают позицию курсора приложениям (Xwayland сообщает последнюю известную точку,
отличить её от актуальной нельзя), а XInput2 видит только X11-окна. Если каретки
нет, бейдж встаёт **по центру сверху** — центр бейджа совпадает с центром экрана.

Для GNOME (X11) пригодны `auto`, `click`, `pointer`, `window`. Для GNOME Wayland
понадобится отдельный движок (Shell extension) — этап M3.

## Движки отрисовки

Бейдж рисуется в собственный буфер и отдаётся композитору. Движок выбирается
автоматически по сессии, смена движка локализована в `Overlay` (`src/main.rs`):

| Движок | Когда | Что даёт | Ограничения |
|---|---|---|---|
| **Wayland layer-shell** | `WAYLAND_DISPLAY` есть и композитор поддерживает `zwlr_layer_shell_v1` (KWin, sway/wlroots) | нет Xwayland, чёткость на HiDPI (`buffer_scale`), поверхность на каждый монитор | позиция курсора недоступна |
| **X11 (Xwayland)** | сессия X11 или GNOME Wayland с Xwayland | работает везде, где есть X-сервер | на Wayland — «размытие» на HiDPI, часть нативных окон не видна |
| **без бейджа** | ни layer-shell, ни X11 | раскладка + трей работают | индикатор не показывается (уведомление один раз) |

Принудительный выбор для отладки:

```sh
LAYOUT_INDICATOR_OVERLAY=wayland layout-indicator --demo EN   # нативный
LAYOUT_INDICATOR_OVERLAY=x11     layout-indicator --demo EN   # через Xwayland
```

`--doctor` показывает, какой движок доступен в текущей сессии.

## Позиция каретки (AT-SPI)

> ⚠️ **Внимание.** Включение accessibility — системная настройка, влияющая на все
> приложения. На проверенной системе (Ubuntu 22.04, KDE Plasma 5.24, Qt 5.15)
> после включения `IsEnabled=true` **Qt-приложения падали с SIGSEGV**
> (Kate, Notepadqq; отчёты в `/var/crash`). Включайте осознанно и выключайте,
> если приложения начали падать:
>
> ```sh
> gdbus call --session --dest org.a11y.Bus --object-path /org/a11y/bus \
>   --method org.freedesktop.DBus.Properties.Set org.a11y.Status IsEnabled "<false>"
> ```
>
> Утилита **сама accessibility не включает** — только использует, если она уже включена.

`positioning: caret` — бейдж появляется у текстовой каретки, а не у мыши.

Требования:

- в сессии включён `org.a11y.Status.IsEnabled`;
- приложение запущено **после** включения (иначе оно не строит дерево доступности);
- для Electron/Chromium может понадобиться `--force-renderer-accessibility`.

Включить accessibility в текущей сессии:

```sh
gdbus call --session --dest org.a11y.Bus --object-path /org/a11y/bus \
  --method org.freedesktop.DBus.Properties.Set org.a11y.Status IsEnabled "<true>"
```

Проверить: `layout-indicator --caret-probe`.

Если каретку получить не удалось, происходит автоматический откат к курсору мыши.
Позиция каретки запрашивается только в момент показа — в простое AT-SPI не опрашивается.

`behavior.deep_search` (по умолчанию `true`) — если быстрый путь не дал каретку,
выполняется полный обход дерева доступности. Нужен для Qt-приложений; первый раз
может занять секунды, затем найденный объект кэшируется по приложению.

**Статус совместимости:** GTK-приложения (gedit, Firefox, Telegram) и Electron —
каретка работает. Qt (Kate, Notepadqq) — каретка зависит от полного обхода; если
приложение не отвечает по a11y-шине, используется фолбэк на мышь. Терминалы
каретку не отдают никогда — там всегда фолбэк.

## Показ при смене окна и фокусе поля

`behavior.show_on_focus: true` — показывать раскладку при переходе в другое окно.
Триггер — смена активного окна, работает **без** accessibility.

| Сессия | Источник события |
|---|---|
| X11 | `_NET_ACTIVE_WINDOW` (X11-свойство) |
| KDE (X11 и Wayland) | KWin-скрипт `layout-indicator-focus` → наш D-Bus-сервис `org.layoutindicator.Focus` |
| GNOME Wayland | недоступно: `_NET_ACTIVE_WINDOW` пуст для нативных окон, публичного API нет (нужно расширения Shell) |

В KDE скрипт живёт в `$XDG_RUNTIME_DIR/layout-indicator/kwin-focus.js`; он только
вызывает наши D-Bus-методы и ничего не меняет. При выходе приложение выгружает его,
при старте — перезагружает (в KWin 5.x сигнал называется `clientActivated`,
в KWin 6 — `windowActivated`, поддерживаются оба).

Тот же скрипт сообщает полноэкранное состояние активного окна — поэтому
`behavior.suppress_fullscreen` работает и под KDE Wayland (на X11 состояние
читается из `_NET_WM_STATE`). В GNOME Wayland подавление по-прежнему недоступно
для нативных окон.

Если accessibility включена, дополнительно срабатывает **фокус на текстовом поле** —
в том числе клик по полю внутри уже активного окна (подписка на
`object:state-changed:focused` через AT-SPI). Перед показом проверяется, что у
элемента есть каретка, поэтому клики по кнопкам и меню бейдж не вызывают.

`behavior.focus_requires_text_field: true` — строгий режим и для смены окна:
бейдж появится только если в окне есть текстовое поле (требует accessibility).

При `positioning: caret` бейдж встаёт у каретки, иначе — по настройке позиционирования.

## Трей

Демон регистрирует иконку через StatusNotifierItem (D-Bus).

- **Левый клик** — пауза / включение индикатора.
- **Правый клик** — меню: приостановить, открыть конфиг, выход.
- В тултипе — текущая раскладка или пометка «Пауза».
- Иконка — чёрный квадрат с белым глифом из `img/ico.png`: вшита в бинарник
  в размерах 22/24/32/48 px, отдельных файлов при установке не требуется.

Если StatusNotifierWatcher недоступен, демон работает без иконки —
это не ошибка, а деградация.

## Ошибки и уведомления

Ошибки, которые пользователь должен заметить, показываются уведомлением рабочего
стола (`org.freedesktop.Notifications`) и дублируются в stderr/journald:

- конфиг не разобран при hot reload (например, дубли ключей или сломанный YAML);
- фатальная ошибка бэкенда на старте.

Это важно при запуске из меню: stderr никуда не виден, а уведомление — видно.

## Автозапуск

```sh
./target/release/layout-indicator --install-autostart
```

Либо вручную — пример файла в [packaging/layout-indicator.desktop](packaging/layout-indicator.desktop).

## Пакет .deb

```sh
packaging/build-deb.sh
```

Собирает `target/debian/layout-indicator_<версия>_<арх>.deb` — только `cargo` и `dpkg-deb`,
никаких дополнительных инструментов. Установка: `sudo apt install ./target/debian/*.deb`.

В `Cargo.toml` также есть метаданные для `cargo-deb`, если он у вас установлен.

Для Arch — заготовка в [packaging/PKGBUILD](packaging/PKGBUILD) (требует публичного репозитория).

## Структура

```
src/
  backend/    источники события смены раскладки (X11)
  presenter/  политика показа (тайминги, фазы, кросс-фейд)
  renderer/   отрисовка бейджа и X11-окно
  config.rs   конфигурация (YAML)
  layout.rs   XKB-группа → код раскладки
  screen.rs   геометрия мониторов (xrandr)
  theme.rs    системная тема и палитра
  instance.rs защита от второго экземпляра
  log.rs      логирование в stderr
spike/        одноразовые прототипы M0 (C/Python)
packaging/    .desktop и прочее для упаковки
docs/         отчёты
```

## Приватность

Утилита работает локально: нет сетевых запросов, нет логирования нажатий
и содержимого полей. Подробнее — PRD §9.

- При `positioning: caret` через AT-SPI читаются только координаты каретки —
  содержимое полей не запрашивается.
- При `show_on_focus` проверяется лишь факт, что в окне есть текстовое поле.
- В логах (`-v`) — только индексы групп, координаты и идентификаторы окон.

## Известные ограничения

- **KDE Wayland**: бейдж рисуется нативно (`wlr-layer-shell`), Xwayland не нужен.
  Поверхность создаётся на каждый монитор, поэтому бейдж появляется на том экране,
  где активное окно (его геометрию сообщает KWin-скрипт); без окна — по центру
  сверху основного. Позиция курсора мыши на Wayland недоступна. Смена окна
  и полноэкранный режим определяются через тот же KWin-скрипт.
- **GNOME Wayland**: layer-shell не поддерживается композитором — бейдж идёт через
  Xwayland; движок кликов (XInput2) нативных окон не видит. Позиция — по каретке
  (если включена accessibility) либо по центру сверху. Требуется выключенное
  «переключение раскладки для каждого окна» (`per-window`). Если Xwayland не
  запущен, приложение **не падает**: работает без бейджа (раскладка + трей)
  и показывает уведомление.
- Позиционирование по умолчанию — у курсора мыши. Режим `caret` требует включённой
  accessibility в сессии и перезапуска приложений (см. `docs/spike-report.md`, M0-05).
- Без включённой accessibility `show_on_focus` срабатывает только на смену окна;
  клик по полю внутри активного окна бейдж не вызовет.
- Если выбран `positioning: caret`, а accessibility выключена, каждый показ ждёт
  ответа AT-SPI до 300 мс и затем откатывается к курсору мыши — бейдж появится
  с задержкой. По умолчанию используется `pointer`.
- Скругления и прозрачность требуют композитора; без него бейдж непрозрачный.
- Смена раскладки по приложению (`SwitchMode=WinClass` в KDE) обрабатывается
  как обычное переключение.

## Лицензия

MIT, см. [LICENSE](LICENSE).
