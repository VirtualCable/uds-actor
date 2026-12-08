use anyhow::Result;

use shared::{
    log,
    ws::{
        server::ServerContext,
        types::{ScreenshotRequest, ScreenshotResponse},
        wait_message_arrival, wait_response,
    },
};

use crate::platform;

// Owned ServerInfo and Platform
pub async fn worker(server_info: ServerContext, platform: platform::Platform) -> Result<()> {
    // Screenshot request come from broker, goes to wsclient, wait for response and send back to broker
    // for this, we use trackers for request/response matching
    let tracker = server_info.tracker.clone();
    let mut rx = server_info.from_ws.subscribe();
    while let Some(env) =
        wait_message_arrival::<ScreenshotRequest>(&mut rx, Some(platform.get_stop())).await
    {
        log::debug!("Received ScreenshotRequest");
        let req_id = if let Some(id) = env.id {
            id
        } else {
            log::error!("ScreenshotRequest missing id");
            continue;
        };

        // Register the request (typed: only a ScreenshotResponse may resolve it)
        let (resolver_rx, id) = tracker
            .register_typed(&shared::ws::types::RpcMessage::ScreenshotRequest(
                ScreenshotRequest,
            ))
            .await;

        // Send screenshot request to wsclient
        let envelope: shared::ws::types::RpcEnvelope<shared::ws::types::RpcMessage> =
            shared::ws::types::RpcEnvelope {
                id: Some(id),
                msg: shared::ws::types::RpcMessage::ScreenshotRequest(ScreenshotRequest),
            };

        if let Err(e) = server_info.to_ws.send(envelope).await {
            log::error!("Failed to send ScreenshotRequest to wsclient: {}", e);
            tracker.deregister(id).await;
        } else {
            log::info!("Sent ScreenshotRequest to wsclient with id {}", id);
        }

        // Wait for response
        let response = wait_response::<ScreenshotResponse>(
            resolver_rx,
            None,
            Some(std::time::Duration::from_secs(3)),
        )
        .await;
        if let Ok(screenshot_response) = response {
            // Send response back to broker
            tracker
                .resolve_ok(
                    req_id,
                    shared::ws::types::RpcMessage::ScreenshotResponse(screenshot_response.0),
                )
                .await
                .ok(); // Consume error silently since request may be already deregistered
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::mock;
    use std::{sync::Arc, time::Duration};

    use shared::ws::types::{RpcEnvelope, RpcMessage};
    use tokio::sync::RwLock;

    #[tokio::test]
    async fn test_screenshot_worker() {
        log::setup_logging("debug", shared::log::LogType::Tests);
        let (server_info, mut wsclient_to_workers_rx) =
            mock::mock_server_info_with_worker_rx().await;
        let mocked_platform = mock::mock_platform().await;
        let platform = mocked_platform.platform.clone();
        let calls = mocked_platform.calls.clone();
        platform.config().write().await.master_token = Some("mastertoken".into());

        let wsclient_to_workers = server_info.from_ws.clone();
        let tracker = server_info.tracker.clone();

        let msg: Arc<RwLock<Vec<RpcEnvelope<RpcMessage>>>> = Arc::new(RwLock::new(Vec::new()));
        // Consume what the worker forwards to the wsclient (to_ws mpsc) and
        // answer the tracker like the real client does, so the worker can
        // serve the next request.
        let _handle = tokio::spawn({
            let msg = msg.clone();
            async move {
                loop {
                    let recv_msg = wsclient_to_workers_rx.recv().await.unwrap();
                    log::info!("Received message from workers_to_wsclient: {:?}", recv_msg);
                    if let Some(id) = recv_msg.id {
                        let _ = tracker
                            .resolve_ok(
                                id,
                                RpcMessage::ScreenshotResponse(ScreenshotResponse {
                                    result: "fake-image".into(),
                                }),
                            )
                            .await;
                    }
                    msg.write().await.push(recv_msg);
                }
            }
        });

        let _handle = tokio::spawn(async move {
            worker(server_info, platform).await.unwrap();
        });

        // Wait to have at least one receiver
        while wsclient_to_workers.receiver_count() == 0 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        log::info!("wsclient_to_workers has receiver");

        // Send 3 screenshot requests: broker requests always carry an id (the
        // worker refuses id-less ones) and the worker serves them in sequence,
        // waiting for each tracked response before the next.
        for i in 1..=3 {
            let req = RpcEnvelope {
                id: Some(i),
                msg: RpcMessage::ScreenshotRequest(ScreenshotRequest),
            };
            if let Err(e) = wsclient_to_workers.send(req) {
                log::error!("Failed to send ScreenshotRequest: {}", e);
            }
        }
        // Wait a bit to let processing happen
        tokio::time::sleep(Duration::from_millis(200)).await;

        // No broker calls here, only forwards to wsclient
        log::info!("calls: {:?}", calls.dump());
        let logged_msgs = msg.read().await;
        log::info!("logged_msgs: {:?}", logged_msgs);
        assert!(logged_msgs.len() == 3);
    }
}
