//! GNOME-бэкенд: раскладка через `gsettings`
//! (`org.gnome.desktop.input-sources`).
//!
//! В GNOME нет D-Bus-сервиса наподобие KDE, но есть настройки:
//! * `sources` — `[('xkb', 'us'), ('xkb', 'ru')]`;
//! * `mru-sources` — те же источники, упорядоченные по последнему использованию:
//!   **активная раскладка — первая в списке**;
//! * `current` — `uint32 N`; в GNOME 46 при переключении ключом он уже не
//!   обновляется (проверено на Ubuntu 24.04), поэтому он лишь запасной вариант.
//!
//! Подписка — на долгоживущий процесс `gsettings monitor`: событийно, без поллинга.

use std::io::{BufRead, BufReader, Lines};
use std::process::{Child, ChildStdout, Command, Stdio};

use anyhow::{Context, Result, bail};

use super::Backend;

const SCHEMA: &str = "org.gnome.desktop.input-sources";

pub struct GnomeBackend {
    /// Долгоживущий `gsettings monitor`; держим, чтобы не убить дочерний процесс.
    _monitor: Child,
    lines: Lines<BufReader<ChildStdout>>,
    /// Коды раскладок в порядке `sources` (индекс = XKB-группа).
    sources: Vec<String>,
    /// Обновляет ли GNOME `mru-sources` — тогда `current` игнорируем,
    /// чтобы не показывать бейдж дважды на одно переключение.
    use_mru: bool,
}

impl GnomeBackend {
    pub fn new() -> Result<Self> {
        let sources = run(&["get", SCHEMA, "sources"])?;
        crate::log::debug(&format!("gnome: sources = {sources:?}"));
        if parse_sources(&sources).is_empty() {
            bail!("GNOME input-sources пуст или недоступен: {sources:?}");
        }

        // per-window: GNOME хранит раскладку отдельно для каждого окна и не пишет
        // активную в `current` — событий не будет вообще.
        if let Ok(value) = run(&["get", SCHEMA, "per-window"]) {
            if value.trim() == "true" {
                crate::log::info(
                    "GNOME: переключение раскладки включено «для каждого окна» (per-window)",
                );
                crate::log::info("GNOME: в этом режиме смена раскладки индикатору не видна");
                crate::notify::show(
                    "Индикатор раскладки: ограничение GNOME",
                    "Включено переключение раскладки для каждого окна (per-window). \
                     GNOME не публикует активную раскладку — индикатор не сможет её показать. \
                     Отключите опцию: Настройки → Клавиатура → «Переключать для каждого окна».",
                );
            }
        }

        // Следим за всем schema: нужны и `mru-sources`, и `sources`, и `current`.
        let mut monitor = Command::new("gsettings")
            .args(["monitor", SCHEMA])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("запуск gsettings monitor")?;

        let stdout = monitor.stdout.take().context("stdout gsettings monitor")?;
        let codes = parse_sources(&sources);
        let use_mru = run(&["get", SCHEMA, "mru-sources"])
            .map(|mru| !parse_sources(&mru).is_empty())
            .unwrap_or(false);
        crate::log::debug(&format!("gnome: mru-sources = {use_mru}"));

        Ok(Self {
            _monitor: monitor,
            lines: BufReader::new(stdout).lines(),
            sources: codes,
            use_mru,
        })
    }
}

impl Backend for GnomeBackend {
    fn current_group(&self) -> Result<u8> {
        // Активная раскладка — первая в `mru-sources`; `current` — запасной путь.
        if self.use_mru {
            if let Ok(mru) = run(&["get", SCHEMA, "mru-sources"]) {
                if let Some(index) = first_mru_index(&self.sources, &mru) {
                    return Ok(index);
                }
            }
        }
        parse_current(&run(&["get", SCHEMA, "current"])?)
    }

    fn next_change(&mut self) -> Result<u8> {
        for line in &mut self.lines {
            let line = line.context("чтение gsettings monitor")?;
            let Some((key, value)) = split_line(&line) else {
                continue;
            };
            match key {
                "sources" => {
                    let codes = parse_sources(value);
                    if !codes.is_empty() {
                        self.sources = codes;
                    }
                }
                "mru-sources" => {
                    if let Some(index) = first_mru_index(&self.sources, value) {
                        return Ok(index);
                    }
                }
                // В GNOME 46 ключ при переключении не меняется; если mru работает,
                // не реагируем, иначе будет двойной показ.
                "current" if !self.use_mru => {
                    if let Ok(index) = parse_current(value) {
                        return Ok(index);
                    }
                }
                _ => {}
            }
        }
        bail!("gsettings monitor завершился")
    }
}

/// `key: value` из вывода `gsettings monitor`.
fn split_line(line: &str) -> Option<(&str, &str)> {
    let (key, value) = line.split_once(':')?;
    Some((key.trim(), value.trim()))
}

/// Индекс раскладки, которая использовалась последней (первая в `mru-sources`).
fn first_mru_index(sources: &[String], mru: &str) -> Option<u8> {
    let code = parse_sources(mru).into_iter().next()?;
    let index = sources.iter().position(|source| *source == code)?;
    Some(index as u8)
}

/// Коды раскладок из настроек GNOME. `None` — недоступно.
pub fn layout_codes() -> Option<Vec<String>> {
    let sources = run(&["get", SCHEMA, "sources"]).ok()?;
    let codes = parse_sources(&sources);
    (!codes.is_empty()).then_some(codes)
}

fn run(args: &[&str]) -> Result<String> {
    let output = Command::new("gsettings")
        .args(args)
        .output()
        .context("запуск gsettings")?;
    if !output.status.success() {
        bail!("gsettings {:?} завершился с ошибкой", args);
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// `[('xkb', 'us'), ('xkb', 'ru')]` → `["US", "RU"]`.
fn parse_sources(text: &str) -> Vec<String> {
    text.split("),")
        .filter_map(|chunk| {
            let mut parts = chunk.split('\'');
            parts.next()?; // до первой кавычки
            parts.next()?; // тип ('xkb')
            parts.next()?; // между кавычками
            let code = parts.next()?;
            (!code.is_empty()).then(|| code.to_ascii_uppercase())
        })
        .collect()
}

/// `uint32 1` или `current: uint32 1` → `1`.
fn parse_current(text: &str) -> Result<u8> {
    let value = text
        .split_whitespace()
        .last()
        .and_then(|token| token.parse::<u32>().ok())
        .context("не удалось разобрать текущую раскладку GNOME")?;
    Ok(value.min(u32::from(u8::MAX)) as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sources_list() {
        assert_eq!(
            parse_sources("[('xkb', 'us'), ('xkb', 'ru')]"),
            vec!["US", "RU"]
        );
        assert_eq!(parse_sources("[('xkb', 'de')]"), vec!["DE"]);
        assert!(parse_sources("[]").is_empty());
    }

    #[test]
    fn mru_first_entry_gives_active_layout() {
        let sources = vec!["US".to_string(), "RU".to_string()];
        assert_eq!(
            first_mru_index(&sources, "[('xkb', 'ru'), ('xkb', 'us')]"),
            Some(1)
        );
        assert_eq!(
            first_mru_index(&sources, "[('xkb', 'us'), ('xkb', 'ru')]"),
            Some(0)
        );
        // Источник, которого нет в списке, индексом не считается.
        assert_eq!(first_mru_index(&sources, "[('xkb', 'de')]"), None);
    }

    #[test]
    fn splits_monitor_line_into_key_and_value() {
        let (key, value) = split_line("mru-sources: [('xkb', 'ru')]").unwrap();
        assert_eq!(key, "mru-sources");
        assert_eq!(value, "[('xkb', 'ru')]");
        assert!(split_line("без двоеточия").is_none());
    }

    #[test]
    fn parses_current_value() {
        assert_eq!(parse_current("uint32 1").unwrap(), 1);
        assert_eq!(parse_current("current: uint32 0").unwrap(), 0);
        assert!(parse_current("мусор").is_err());
    }

    #[test]
    fn live_schema_is_readable() {
        // На машине без GNOME-схем вернётся None — это нормально.
        if let Some(codes) = layout_codes() {
            assert!(!codes.is_empty());
        }
    }
}
