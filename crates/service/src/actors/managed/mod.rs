use anyhow::Result;

use shared::{broker::api::types::LogLevel, config::ActorOsAction, log, ws::server};

use crate::{common, platform, workers};

/// Report a fatal OS-config error to both the local log and the broker.
///
/// During the OS-config phase (rename/join domain) the actor has no local
/// websocket client yet, so failures never reach the admin "Registros" panel
/// and the service just keeps restarting. The broker token/secret are already
/// set at this point (initialize() has run), so we can POST /log here.
/// Best-effort: if the broker call fails, we keep the original error anyway.
async fn report_fatal(platform: &platform::Platform, message: &str) {
    log::error!("{}", message);
    let _ = platform
        .broker_api()
        .write()
        .await
        .log(LogLevel::Error, message)
        .await;
}

pub async fn run(platform: platform::Platform) -> Result<()> {
    log::info!("Managed service starting");

    // Ensure we have all requisites to start
    common::wait_for_readyness(&platform).await?;

    log::debug!("Platform initialized with config: {:?}", platform.config());

    // force time sync on managed startup
    #[cfg(test)]
    if let Err(e) = platform.system().force_time_sync() {
        log::warn!("Failed to force time sync on startup: {}", e);
    }

    #[cfg(not(test))]
    tokio::spawn({
        let platform = platform.clone();
        async move {
            let start_time = std::time::Instant::now();
            let mut attempt = 1;
            let max_duration = std::time::Duration::from_secs(120);
            let interval = std::time::Duration::from_secs(10);
            let stop = platform.get_stop();

            loop {
                tokio::select! {
                    _ = tokio::time::sleep(interval) => {}
                    _ = stop.wait() => {
                        log::debug!("Time sync task stopped during wait");
                        return;
                    }
                }

                log::debug!("Attempting time sync (attempt {})", attempt);
                match platform.system().force_time_sync() {
                    Ok(()) => {
                        log::info!("Time sync successful");
                        break;
                    }
                    Err(e) => {
                        if start_time.elapsed() >= max_duration {
                            log::warn!(
                                "Failed to force time sync after retrying for 120 seconds: {}",
                                e
                            );
                            break;
                        }
                        attempt += 1;
                    }
                }
            }
        }
    });

    // Initialize broker on every start. The initialize REST call is
    // re-evaluated every time the service starts, including after restoring
    // a snapshot where the domain trust expired.
    // Note: `common::initialize` also wires the log forwarder with the
    // updated `own_token` after the broker handshake, so subsequent service
    // log events are forwarded to the broker with the correct per-deployment
    // token (not the master token).

    if let Err(e) = crate::common::initialize(&platform).await {
        log::error!("Failed to initialize managed actor with broker: {}", e);
        return Err(anyhow::anyhow!(
            "Failed to initialize managed actor with broker: {}",
            e
        ));
    }

    if crate::computer::process_command(&platform, crate::computer::CommandType::RunOnce, &[]).await
    {
        // If runonce was executed, exit
        log::info!("Exiting after runonce execution as requested");
        return Ok(());
    }

    if let Some(os_data) = platform.config().read().await.config.os.clone() {
        match os_data.action {
            ActorOsAction::None => {
                log::debug!("No OS action requested");
            }
            ActorOsAction::Rename => {
                log::info!("OS action requested: Rename to '{}'", os_data.name);

                // Win/Linux random-password OS managers send the new password
                // in the `custom` payload. Apply it before renaming so the change
                // is in place by the time the broker hands the credential over
                // to the transport.
                if let Some(custom) = os_data.custom.as_ref()
                    && let Some(new_password) = custom.get("new_password").and_then(|v| v.as_str())
                {
                    let username = custom
                        .get("username")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    if username.is_empty() {
                        log::warn!(
                            "Rename carries a new_password but no username; \
                                 skipping password change to avoid NetUserChangePassword \
                                 with an empty user"
                        );
                    } else {
                        // Domain-joined machines are managed through the `rename_ad`
                        // flow, which never rotates local account passwords. A
                        // `rename` action carrying a password change for a
                        // domain-joined machine is therefore never legitimate
                        // (misconfigured deployment, or a forged payload on an
                        // unverified channel): refuse it. The membership query is
                        // local (NetGetJoinInformation / `realm list`), so a network
                        // attacker cannot influence its outcome; if the query fails
                        // we keep the legacy behaviour rather than break the
                        // workgroup password-rotation workflow.
                        let domain_joined = match platform.system().get_domain_name() {
                            Ok(Some(domain)) => {
                                log::warn!(
                                    "Machine is joined to domain '{}'; refusing password \
                                     change for '{}' (password rotation applies to \
                                     workgroup machines only)",
                                    domain,
                                    username
                                );
                                true
                            }
                            Ok(None) => false,
                            Err(e) => {
                                log::warn!(
                                    "Cannot determine domain membership ({}); \
                                     proceeding with password change",
                                    e
                                );
                                false
                            }
                        };
                        if !domain_joined {
                            let old_password = custom
                                .get("password")
                                .and_then(|v| v.as_str())
                                .unwrap_or("");
                            log::info!(
                                "Changing password for user '{}' as requested by OS manager",
                                username
                            );
                            if let Err(e) = platform.system().change_user_password(
                                username,
                                old_password,
                                new_password,
                            ) {
                                log::error!(
                                    "change_user_password for '{}' failed: {}. \
                                         Broker will now hold a password that does not match \
                                         the one on the machine.",
                                    username,
                                    e
                                );
                            }
                        }
                    }
                }

                match crate::computer::rename_computer(&platform, os_data.name.as_str()).await {
                    Ok(true) => {
                        // Reboot to apply changes
                        log::info!("Rebooting system to apply rename");
                        platform.system().reboot(None)?;
                        return Ok(()); // We can exit here, system is rebooting
                    }
                    Ok(false) => {} // Already has the correct name, skips reboot
                    Err(e) => {
                        // Surface the failure on the admin panel before returning, otherwise
                        // the service just restarts with an empty "Registros" panel.
                        let msg = format!("Rename to '{}' failed: {}", os_data.name, e);
                        report_fatal(&platform, &msg).await;
                        return Err(anyhow::anyhow!(msg));
                    }
                }
            }
            ActorOsAction::JoinDomain => {
                log::info!(
                    "OS action requested: Join domain with name '{}'",
                    os_data.name
                );
                match crate::computer::join_domain(
                    &platform,
                    os_data.name.as_str(),
                    os_data.custom.clone(),
                )
                .await
                {
                    Ok(true) => {
                        // Reboot to apply changes
                        log::info!("Rebooting system to apply domain join");
                        platform.system().reboot(None)?;
                        return Ok(()); // We can exit here, system is rebooting
                    }
                    Ok(false) => {} // Already has the correct name and domain, skips reboot
                    Err(e) => {
                        // Same reasoning as rename: a failed NetJoinDomain (e.g. Win32 error 2,
                        // ERROR_FILE_NOT_FOUND -> DC/OU not found) should reach the admin panel
                        // instead of a silent restart.
                        let msg = format!("Domain join for '{}' failed: {}", os_data.name, e);
                        report_fatal(&platform, &msg).await;
                        return Err(anyhow::anyhow!(msg));
                    }
                }
            }
        }
    } else {
        log::debug!("No OS data action requested");
    }

    log::debug!("Starting post config commands");
    // Post-config command will run, but no reboot will be done after it
    crate::computer::process_command(&platform, crate::computer::CommandType::PostConfig, &[])
        .await;

    log::debug!("Sending ready to broker");
    // Notify ready to broker, will return TLS certs
    // Note: The server is started after this, as we need the certs to start it
    // Is not expected to receive any calls before server is started (and will not)
    let broker = platform.broker_api();
    let ip = platform
        .system()
        .get_network_info()?
        .first()
        .cloned()
        .map(|ni| ni.ip_addr)
        .unwrap_or_default();

    let cert_info = broker
        .write()
        .await
        .ready(ip.as_str(), shared::consts::UDS_PORT)
        .await
        .map_err(|e| {
            log::error!("Failed to initialize with broker: {:?}", e);
            anyhow::anyhow!("Failed to initialize with broker: {:?}", e)
        })?;

    // Spawn the webserver/websocket server
    // Initialize the Webserver/Websocket server (webserver for public part, websocket for local client comms)
    let (server_info, _server_task) = server::start_server(
        cert_info.clone(),
        platform.get_stop(),
        platform
            .broker_api()
            .read()
            .await
            .get_secret()
            .unwrap()
            .to_string(),
        Some(shared::consts::UDS_PORT),
        platform
            .config()
            .read()
            .await
            .ssl_ciphers()
            .map(|s| s.to_string()),
    )
    .await?;

    log::info!("Webserver/Websocket server started");

    // create the ip watcher task
    // Will simply stop the service if ip changes
    // Allowing the system to restart it cleanly
    // It watches the SAME subnet as the readiness gate, so losing (or swapping)
    // an in-subnet interface re-gates readiness instead of latching the old set.
    tokio::spawn({
        let platform = platform.clone();
        async move {
            let subnet = platform
                .config()
                .read()
                .await
                .restrict_net
                .clone()
                .filter(|s| !s.trim().is_empty());
            if let Err(e) = common::interfaces_watch_task(&platform, subnet).await {
                log::error!("Error in interfaces watch task: {}", e);
            }
        }
    });

    log::debug!("Starting workers");

    // Create workers for requests, wsclient communication, etc.
    workers::create_workers(server_info.clone(), platform.clone()).await;

    log::debug!("Workers started, waiting for stop signal");

    // Simply wait here until stop is signaled
    platform.get_stop().wait().await;
    log::info!("Managed service stopping");
    Ok(())
}

#[cfg(test)]
mod tests;
