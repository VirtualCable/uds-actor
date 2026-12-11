#[cfg(test)]
use super::*;

use shared::log;

use crate::testing::mock::mock_platform;

#[tokio::test]
async fn test_async_main_stops_managed() {
    log::setup_logging("debug", log::LogType::Tests);

    let mocked_platform = mock_platform().await;
    let platform = mocked_platform.platform.clone();
    platform.config().write().await.own_token = Some("dummy_token".to_string());
    platform.config().write().await.actor_type = ActorType::Managed;

    let restart_flag = platform.get_restart_flag();
    let stop = platform.get_stop();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        stop.set();
    });
    let result = async_main(platform).await;
    assert!(result.is_ok());
    // Clean stop must NOT request a restart
    assert!(!restart_flag.load(Ordering::Relaxed));
}

#[tokio::test]
async fn test_async_main_requests_restart_on_error() {
    log::setup_logging("debug", log::LogType::Tests);

    let mocked_platform = mock_platform().await;
    let platform = mocked_platform.platform.clone();
    platform.config().write().await.own_token = Some("dummy_token".to_string());
    platform.config().write().await.actor_type = ActorType::Managed;
    // Simulate broker unavailable at startup
    mocked_platform.broker_api.write().await.init_error = Some("broker down".into());

    let restart_flag = platform.get_restart_flag();
    let result = async_main(platform).await;
    // The error is logged and conveyed via restart_flag so the service manager
    // retries (SCM failure actions on Windows, Restart=on-failure on systemd)
    assert!(result.is_ok());
    assert!(restart_flag.load(Ordering::Relaxed));
}

#[tokio::test]
async fn test_async_main_stops_unmanaged() {
    log::setup_logging("debug", log::LogType::Tests);

    let mocked_platform = mock_platform().await;
    let platform = mocked_platform.platform.clone();
    platform.config().write().await.master_token = Some("dummy_token".to_string());
    platform.config().write().await.actor_type = ActorType::Unmanaged;

    let stop = platform.get_stop();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        stop.set();
    });
    let result = async_main(platform).await;
    assert!(result.is_ok());
}
