//! GNOME-бэкенд: раскладка через `gsettings`
//! (`org.gnome.desktop.input-sources`).
//!
//! В GNOME нет D-Bus-сервиса наподобие KDE, но есть настройки:
//! * `sources` — `[('xkb', 'us'), ('xkb', 'ru')]`;
//! * `current` — `uint32 N`;
//! * `gsettings monitor … current` печатает `current: uint32 N` при смене.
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
}

impl GnomeBackend {
    pub fn new() -> Result<Self> {
        let sources = run(&["get", SCHEMA, "sources"])?;
        crate::log::debug(&format!("gnome: sources = {sources:?}"));
        if parse_sources(&sources).is_empty() {
            bail!("GNOME input-sources пуст или недоступен: {sources:?}");
        }

        let mut monitor = Command::new("gsettings")
            .args(["monitor", SCHEMA, "current"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("запуск gsettings monitor")?;

        let stdout = monitor.stdout.take().context("stdout gsettings monitor")?;
        Ok(Self {
            _monitor: monitor,
            lines: BufReader::new(stdout).lines(),
        })
    }
}

impl Backend for GnomeBackend {
    fn current_group(&self) -> Result<u8> {
        parse_current(&run(&["get", SCHEMA, "current"])?)
    }

    fn next_change(&mut self) -> Result<u8> {
        for line in &mut self.lines {
            let line = line.context("чтение gsettings monitor")?;
            if let Ok(index) = parse_current(&line) {
                return Ok(index);
            }
        }
        bail!("gsettings monitor завершился")
    }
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
