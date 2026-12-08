// Copyright (c) 2025 Virtual Cable S.L.U.
// All rights reserved.
//
// Redistribution and use in source and binary forms, with or without modification,
// are permitted provided that the following conditions are met:
//
//    * Redistributions of source code must retain the above copyright notice,
//      this list of conditions and the following disclaimer.
//    * Redistributions in binary form must reproduce the above copyright notice,
//      this list of conditions and the following disclaimer in the documentation
//      and/or other materials provided with the distribution.
//    * Neither the name of Virtual Cable S.L.U. nor the names of its contributors
//      may be used to endorse or promote products derived from this software
//      without specific prior written permission.
//
// THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS"
// AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE
// IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE
// DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR CONTRIBUTORS BE LIABLE
// FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL
// DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR
// SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER
// CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY,
// OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
// OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
/*!
Author: Adolfo Gómez, dkmaster at dkmon dot com
*/
use anyhow::Result;

use shared::{
    log,
    ws::{server::ServerContext, types::Close, wait_message_arrival},
};

use crate::platform;

pub async fn worker(server_info: ServerContext, platform: platform::Platform) -> Result<()> {
    // Note that logout is a simple notification. No response expected (in fact, will return "ok" immediately)
    let mut rx = server_info.from_ws.subscribe();
    let broker_api = platform.broker_api();
    while let Some(env) = wait_message_arrival::<Close>(&mut rx, Some(platform.get_stop())).await {
        log::debug!("Received LogoutRequest with id {:?}", env.id);
        let user_info = platform.get_user_info().write().await.take();
        if let Some(user) = user_info {
            let interfaces = platform.system().get_network_info()?;
            // Local session state is already cleared (the client is gone). Retry the
            // broker logout with the taken value so a transient broker outage at
            // channel-close does not orphan the broker-side session (CWE-459).
            let reason = format!("{} (closed)", user.username);
            let mut backoff = std::time::Duration::from_millis(500);
            let mut last_err = None;
            for attempt in 0..3u8 {
                let res = broker_api
                    .write()
                    .await
                    .logout(
                        interfaces.as_slice(),
                        reason.as_str(),
                        user.session_type.as_str(),
                        user.session_id.as_deref().unwrap_or(""),
                    )
                    .await;
                match res {
                    Ok(_) => {
                        log::debug!("Processed LogoutRequest for user {}", user.username);
                        last_err = None;
                        break;
                    }
                    Err(err) => {
                        log::warn!(
                            "Logout on close failed (attempt {}): {:?}",
                            attempt + 1,
                            err
                        );
                        last_err = Some(err);
                        if attempt < 2 {
                            tokio::time::sleep(backoff).await;
                            backoff =
                                std::cmp::min(backoff * 2, std::time::Duration::from_secs(8));
                        }
                    }
                }
            }
            if let Some(err) = last_err {
                log::error!(
                    "Logout failed for user {} after retries: {:?}",
                    user.username,
                    err
                );
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {

    use shared::ws::types::{RpcEnvelope, RpcMessage};

    use super::*;
    use crate::testing::mock;
    use std::time::Duration;

    #[tokio::test]
    async fn test_logout_worker() {
        log::setup_logging("debug", shared::log::LogType::Tests);
        let server_info = mock::mock_server_info().await;
        let mocked_platform = mock::mock_platform().await;
        let platform = mocked_platform.platform.clone();
        let calls = mocked_platform.calls.clone();
        platform.config().write().await.master_token = Some("mastertoken".into());

        // Set a logged-in user
        platform
            .get_user_info()
            .write()
            .await
            .replace(platform::UserInfo {
                username: "testuser".into(),
                session_type: "testsession".into(),
                session_id: Some("testsessionid".into()),
            });

        let wsclient_to_workers = server_info.from_ws.clone();
        let _handle = tokio::spawn(async move {
            worker(server_info, platform).await.unwrap();
        });

        // Wait to have at least one receiver
        while wsclient_to_workers.receiver_count() == 0 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        log::info!("wsclient_to_workers has receiver");

        // Send 3 close requests
        for _i in 0..3 {
            let req = RpcEnvelope {
                id: None,
                msg: RpcMessage::Close(Close),
            };
            if let Err(e) = wsclient_to_workers.send(req) {
                log::error!("Failed to send LogoutRequest: {}", e);
            }
        }
        // Wait a bit to let processing happen
        tokio::time::sleep(Duration::from_millis(200)).await;

        // Inspect dummy broker_api
        log::info!("calls: {:?}", calls.dump());

        assert!(calls.count_calls("broker_api::logout(") == 1);
    }
}
