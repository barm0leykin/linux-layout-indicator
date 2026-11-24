//! Уведомления рабочего стола (`org.freedesktop.Notifications`).
//!
//! Нужны, чтобы ошибки были видны пользователю, который запустил приложение
//! из меню и не видит stderr. Отправка — «выстрелил и забыл» в отдельном потоке:
//! зависший сервис уведомлений не должен блокировать главный цикл.

use std::collections::HashMap;
use std::thread;

use zbus::blocking::Connection;
use zbus::zvariant::Value;

const APP_NAME: &str = "Layout Indicator";
const SERVICE: &str = "org.freedesktop.Notifications";
const PATH: &str = "/org/freedesktop/Notifications";
const INTERFACE: &str = "org.freedesktop.Notifications";
const ICON: &str = "dialog-warning";
const TIMEOUT_MS: i32 = 8000;

/// Показать уведомление. Не блокирует вызывающий поток, ошибки только в лог.
pub fn show(summary: &str, body: &str) {
    let summary = summary.to_string();
    let body = body.to_string();
    thread::spawn(move || match send(&summary, &body) {
        Ok(()) => crate::log::debug("уведомление отправлено"),
        Err(err) => crate::log::debug(&format!("уведомление не отправлено: {err}")),
    });
}

fn send(summary: &str, body: &str) -> anyhow::Result<()> {
    let connection = Connection::session()?;
    let hints: HashMap<String, Value<'static>> = HashMap::new();
    let args = (
        APP_NAME,
        0u32,
        ICON,
        summary,
        body,
        Vec::<String>::new(),
        hints,
        TIMEOUT_MS,
    );
    connection.call_method(Some(SERVICE), PATH, Some(INTERFACE), "Notify", &args)?;
    Ok(())
}
