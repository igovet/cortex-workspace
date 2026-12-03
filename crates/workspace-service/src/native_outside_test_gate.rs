//! Deterministic crash boundaries for the disposable outside-command fixture.
use cortex_core::CoreResult;
use std::{io::Write, os::unix::fs::OpenOptionsExt, path::Path};

pub(crate) async fn before_registration(argv: &[String], pid: u32) -> CoreResult<()> {
    rendezvous(argv, "pre", pid).await
}

async fn rendezvous(argv: &[String], phase: &str, pid: u32) -> CoreResult<()> {
    let Some(sentinel) = std::env::var_os("CORTEX_TEST_OUTSIDE_SENTINEL") else {
        return Ok(());
    };
    if std::env::var("CORTEX_TEST_OUTSIDE_PHASE").as_deref().ok() != Some(phase)
        || !argv
            .iter()
            .any(|arg| Path::new(arg).as_os_str() == sentinel.as_os_str())
    {
        return Ok(());
    }
    let Some(marker) = std::env::var_os("CORTEX_TEST_OUTSIDE_RENDEZVOUS") else {
        return Ok(());
    };
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&marker)?;
    writeln!(file, "{phase} {pid}")?;
    file.sync_all()?;
    drop(file);
    std::future::pending::<CoreResult<()>>().await
}
