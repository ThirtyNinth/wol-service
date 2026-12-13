use std::ffi::{OsStr, OsString};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::{SocketAddr, UnixDatagram};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tracing::{error, info, warn};
use tracing_subscriber::{filter::LevelFilter, EnvFilter};

use super::run_service;

pub fn run(command: Vec<OsString>) -> Result<(), Box<dyn std::error::Error>> {
    // stdout → journald. Под systemd (NOTIFY_SOCKET установлен) — INFO как у службы;
    // ручной запуск — отладочный DEBUG. Уровень задаётся переменной WOL_LOG.
    let default_level = if std::env::var_os("NOTIFY_SOCKET").is_some() {
        LevelFilter::INFO
    } else {
        LevelFilter::DEBUG
    };
    let filter = EnvFilter::builder()
        .with_env_var("WOL_LOG")
        .with_default_directive(default_level.into())
        .from_env_lossy();
    tracing_subscriber::fmt().with_env_filter(filter).init();

    let running = Arc::new(AtomicBool::new(true));
    let r = running.clone();
    if let Err(e) = ctrlc::set_handler(move || {
        info!("Получен сигнал завершения, останавливаемся...");
        r.store(false, Ordering::SeqCst);
    }) {
        // Без обработчика systemd остановит процесс по SIGTERM принудительно.
        error!(error = %e, "Не удалось установить обработчик сигналов");
    }

    // Адрес systemd-сокета читаем один раз и сразу удаляем переменную из
    // окружения — иначе NOTIFY_SOCKET унаследуют дочерние процессы
    // (исполняемая команда). Кэшированный адрес используем сами для READY=1
    // и пингов WATCHDOG=1: sd_notify::notify(unset_env=true, ...) при первом
    // вызове удаляет переменную, после чего все дальнейшие пинги молча
    // теряются — systemd убивает службу по Watchdog timeout.
    let notify_socket = std::env::var_os("NOTIFY_SOCKET");
    if notify_socket.is_some() {
        std::env::remove_var("NOTIFY_SOCKET");
    }

    if let Some(path) = notify_socket.as_deref() {
        if let Err(e) = notify_systemd(path, "READY=1") {
            error!(error = %e, "Не удалось отправить READY=1");
        }
    }

    info!("WOL сервис запущен");

    let mut usec: u64 = 0;
    let watchdog_enabled = sd_notify::watchdog_enabled(true, &mut usec);
    let heartbeat_interval = if watchdog_enabled {
        Some(Duration::from_micros(usec) / 2)
    } else {
        None
    };

    if let Some(interval) = heartbeat_interval {
        match notify_socket {
            None => warn!("Watchdog включён, но NOTIFY_SOCKET отсутствует — пинги невозможны"),
            Some(path) => {
                info!("Systemd watchdog активен, интервал пингов {:?}", interval);
                let running_hb = running.clone();
                std::thread::spawn(move || {
                    while running_hb.load(Ordering::SeqCst) {
                        std::thread::sleep(interval);
                        if running_hb.load(Ordering::SeqCst) {
                            if let Err(e) = notify_systemd(&path, "WATCHDOG=1") {
                                warn!(error = %e, "Не удалось отправить WATCHDOG=1");
                            }
                        }
                    }
                });
            }
        }
    }

    run_service(running, &command)?;
    // Ошибка (например, порт занят) уйдёт в main как код выхода 1 —
    // journald зафиксирует её, а не «тихий» успешный останов.

    info!("WOL сервис остановлен");
    Ok(())
}

/// Отправляет одну systemd-нотификацию («READY=1», «WATCHDOG=1», …)
/// по заранее прочитанному адресу NOTIFY_SOCKET.
fn notify_systemd(socket: &OsStr, state: &str) -> std::io::Result<()> {
    let addr = if let Some(name) = socket.as_bytes().strip_prefix(b"@") {
        // Абстрактный сокет: systemd задаёт адрес с префиксом '@'.
        SocketAddr::from_abstract_name(name)?
    } else {
        SocketAddr::from_pathname(std::path::Path::new(socket))?
    };
    UnixDatagram::unbound()?.send_to_addr(state.as_bytes(), &addr)?;
    Ok(())
}
