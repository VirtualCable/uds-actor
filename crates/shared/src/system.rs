// Copyright (c) 2025 Virtual Cable S.L.U.
// All rights reserved.
// Redistribution and use in source and binary forms, with or without modification,
// are permitted provided that the following conditions are met:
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

// Shared operations trait for platform-specific implementations.
// This file defines a platform-agnostic trait with the public methods
// implemented for Windows in `shared::windows::operations`.
//
// NOTE: I use primitive types for platform-specific flags (e.g. reboot flags
// are represented as `Option<u32>`) to keep the trait cross-platform.
// The Windows implementation will convert those into the appropriate
// Windows-specific types.
use anyhow::Result;

use crate::log;

// Struct for a network interface information
#[derive(Debug, Clone)]
pub struct NetworkInterface {
    pub name: String,
    pub ip_addr: String,
    pub mac: String,
}

impl NetworkInterface {
    /// True when `spec` is usable as a subnet filter: empty (no restriction) or a
    /// parseable CIDR network (ipnetwork requires the prefix, e.g. `10.0.0.0/24`).
    /// Config-save paths use this to reject malformed restrict_net values with a
    /// visible error instead of letting them silently disable the restriction.
    pub fn is_valid_subnet(spec: &str) -> bool {
        let spec = spec.trim();
        spec.is_empty() || spec.parse::<ipnetwork::IpNetwork>().is_ok()
    }

    /// Check if this interface's IP is inside the given subnet (IPv4 or IPv6).
    pub fn in_subnet(&self, subnet: Option<&str>) -> bool {
        // If no subnet provided, always valid
        let Some(subnet_str) = subnet else {
            return true;
        };

        // If empty, also always valid
        if subnet_str.trim().is_empty() {
            return true;
        }

        // Try to parse subnet. Fail CLOSED: an unparseable restriction must not
        // be treated as "no filter" (that silently admitted out-of-subnet
        // interfaces through the readiness gate); drop the interface and shout.
        let Ok(net) = subnet_str.parse::<ipnetwork::IpNetwork>() else {
            crate::log::warn!(
                "Invalid restrict_net value {subnet_str:?}: no interface can match it (fail-closed)"
            );
            return false;
        };

        // Try to parse interface IP
        match self.ip_addr.parse::<std::net::IpAddr>() {
            Ok(addr) => net.contains(addr),
            Err(_) => false,
        }
    }
}

#[derive(Clone)]
pub struct JoinDomainOptions {
    pub domain: String,
    pub account: String,
    pub password: String,
    pub ou: Option<String>,
    // Additional options from custom data
    // These are optional and can be set to None if not provided
    pub client_software: Option<String>,
    pub server_software: Option<String>,
    pub membership_software: Option<String>,
    pub ssl: Option<bool>,
    pub automatic_id_mapping: Option<bool>,
}

impl std::fmt::Debug for JoinDomainOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JoinDomainOptions")
            .field("domain", &self.domain)
            .field("account", &self.account)
            .field("ou", &self.ou)
            .field("client_software", &self.client_software)
            .field("server_software", &self.server_software)
            .field("membership_software", &self.membership_software)
            .field("ssl", &self.ssl)
            .field("automatic_id_mapping", &self.automatic_id_mapping)
            .finish()
    }
}

pub trait System: Send + Sync {
    /// Check if the current user has the necessary permissions to perform administrative tasks.
    fn check_permissions(&self) -> Result<()>;

    /// Get the computer name.
    /// Returns the hostname of the computer.
    fn get_computer_name(&self) -> Result<String>;

    /// Get the domain name the computer is joined to.
    /// Returns `Ok(None)` if the computer is not joined to any domain.
    fn get_domain_name(&self) -> Result<Option<String>>;

    /// Renames the computer to `new_name`.
    /// This may require a reboot to take effect.
    fn rename_computer(&self, new_name: &str) -> Result<()>;

    /// Joins the computer to a domain with the given options.
    /// The `options` struct contains all necessary information for joining the domain.
    fn join_domain(&self, options: &JoinDomainOptions) -> Result<()>;

    /// Ensures that the machine account is healthy inside its domain.
    ///
    /// This is the smart variant of `join_domain`, designed to also recover from
    /// situations where the machine has already been joined, but its secure
    /// channel trust with the domain controller has been broken (e.g. machine
    /// account password expired after restoring a long-lived snapshot).
    ///
    /// Behavior contract:
    /// - If the computer is not joined to the requested domain, it is joined
    ///   (delegating to `join_domain`) and `Ok(true)` is returned (reboot required).
    /// - If the computer is joined to the requested domain and the secure channel
    ///   trust is healthy, no action is taken and `Ok(false)` is returned.
    /// - If the computer is joined but the secure channel is broken, the trust
    ///   is repaired using `options.account`/`options.password`. On platforms
    ///   where this can be done without a reboot (e.g. Windows via Netlogon
    ///   password change), `Ok(false)` is returned; otherwise the machine is
    ///   re-joined and `Ok(true)` is returned.
    fn ensure_domain_membership(&self, options: &JoinDomainOptions) -> Result<bool>;

    /// Change the password for a user.
    /// This may require the old password, depending on the platform and user privileges.
    fn change_user_password(
        &self,
        user: &str,
        old_password: &str,
        new_password: &str,
    ) -> Result<()>;

    fn get_os_version(&self) -> Result<String>;

    /// Reboot the machine. `flags` is an optional platform-specific bitmask
    /// represented as `u32` here; the platform implementation must convert it
    /// to the platform-specific flags type.
    fn reboot(&self, flags: Option<u32>) -> Result<()>;

    /// Log off the current user.
    fn logoff(&self) -> Result<()>;

    // Initializes the idle timer mechanism, if required by the platform.
    // This should be called once during startup.
    fn init_idle_timer(&self, min_required: u64) -> Result<()>;

    /// Get information about the network interfaces on the machine.
    /// This should return a list of all network interfaces, including their IP and MAC addresses.
    /// Excludes loopback and link-local addresses.
    fn get_network_info(&self) -> Result<Vec<NetworkInterface>>;

    // Implicitly, get first interface (if any)
    fn get_first_network_interface(&self) -> Result<NetworkInterface> {
        let ifaces = self.get_network_info()?;
        ifaces
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("No network interfaces found on this machine"))
    }

    /// Get the duration the system has been idle (no user input) as a `Duration`.
    /// The definition of "idle" in our case is the time since the last user interaction.
    fn get_idle_duration(&self) -> Result<std::time::Duration>;

    /// Get the current user logged into the system.
    fn get_current_user(&self) -> Result<String>;

    // Get the type of session (e.g., "console", "rdp", etc.)
    fn get_session_type(&self) -> Result<String>;

    /// Force a time synchronization with the time server.
    fn force_time_sync(&self) -> Result<()>;

    /// Protect a file so that only the owner can read/write it.
    /// This is useful for configuration files containing sensitive information.
    /// On Unix, this typically sets permissions to 600. On Windows, it modifies the ACLs.
    fn protect_file_for_owner_only(&self, path: &str) -> Result<()>;

    // Make whatever is is needed to allow the user to connect via RDP
    // This may include enabling RDP, configuring firewall, etc.
    // On windows, basically ensures that the user is in the "Remote Desktop Users" group
    // Linux and macOs, does nothing right now
    fn ensure_user_can_rdp(&self, user: &str) -> Result<()>;

    // This specifically checks if there is any installation in progress (like Windows Update)
    // On unix, this will always return false
    fn is_some_installation_in_progress(&self) -> Result<bool>;

    // Get an screenshot of the current desktop
    fn get_screenshot(&self) -> Result<Vec<u8>> {
        log::info!("Screenshot requested (stub)");
        // TODO: Implement screenshot functionality for each platform
        const PNG_1X1_TRANSPARENT: &[u8] = &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9C, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00,
            0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        Ok(PNG_1X1_TRANSPARENT.to_vec())
    }
}

// Re-export the Windows concrete implementation when building for Windows.
#[cfg(target_os = "windows")]
pub use crate::windows::system::new_system;

#[cfg(target_family = "unix")]
pub use crate::unix::system::new_system;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_single_interface_in_subnet() {
        let iface = NetworkInterface {
            name: "eth0".to_string(),
            mac: "00:11:22:33:44:55".to_string(),
            ip_addr: "192.168.1.10".to_string(),
        };
        assert!(iface.in_subnet(Some("192.168.1.0/24")));
        assert!(!iface.in_subnet(Some("192.168.2.0/24")));
    }

    #[test]
    fn invalid_subnet_fails_closed() {
        let iface = NetworkInterface {
            name: "eth0".to_string(),
            mac: "00:11:22:33:44:55".to_string(),
            ip_addr: "192.168.1.10".to_string(),
        };
        // Regression for restrict-net-failopen: malformed values used to return
        // true ("no filter"), silently admitting any interface. Now nothing
        // matches, which is the fail-closed direction.
        for bad in ["not-a-network", "10.0.0.0/33", "10.0.0.0//24"] {
            assert!(!iface.in_subnet(Some(bad)), "{bad} must not match anything");
        }
        // A bare address is a valid /32 network (ipnetwork semantics): it filters
        // to that exact address, so it must not match a different IP.
        assert!(!iface.in_subnet(Some("10.0.0.0")));
        let exact = NetworkInterface {
            name: "eth0".to_string(),
            mac: "00:11:22:33:44:55".to_string(),
            ip_addr: "10.0.0.0".to_string(),
        };
        assert!(exact.in_subnet(Some("10.0.0.0")), "/32 matches itself");
        // Empty/None remain valid "no restriction" values.
        assert!(iface.in_subnet(None));
        assert!(iface.in_subnet(Some("")));
        assert!(iface.in_subnet(Some("  ")));
    }

    #[test]
    fn is_valid_subnet_accepts_only_usable_values() {
        assert!(NetworkInterface::is_valid_subnet(""));
        assert!(NetworkInterface::is_valid_subnet("192.168.1.0/24"));
        assert!(NetworkInterface::is_valid_subnet("fd00::/64"));
        assert!(
            NetworkInterface::is_valid_subnet("10.0.0.0"),
            "bare address is a valid /32"
        );
        assert!(!NetworkInterface::is_valid_subnet("garbage"));
        assert!(!NetworkInterface::is_valid_subnet("10.0.0.0/33"));
    }

    #[test]
    fn test_multiple_interfaces_in_subnet() {
        let ifaces = [
            NetworkInterface {
                name: "eth0".to_string(),
                mac: "00:11:22:33:44:55".to_string(),
                ip_addr: "192.168.1.10".to_string(),
            },
            NetworkInterface {
                name: "eth1".to_string(),
                mac: "00:11:22:33:44:56".to_string(),
                ip_addr: "192.168.1.11".to_string(),
            },
            NetworkInterface {
                name: "eth2".to_string(),
                mac: "00:11:22:33:44:57".to_string(),
                ip_addr: "192.168.1.12".to_string(),
            },
            // Not in subnet
            NetworkInterface {
                name: "eth3".to_string(),
                mac: "00:11:22:33:44:58".to_string(),
                ip_addr: "192.168.2.10".to_string(),
            },
        ];
        let in_subnet: Vec<_> = ifaces
            .iter()
            .filter(|iface| iface.in_subnet(Some("192.168.1.0/24")))
            .collect();
        assert_eq!(in_subnet.len(), 3);
        let not_in_subnet: Vec<_> = ifaces
            .iter()
            .filter(|iface| !iface.in_subnet(Some("192.168.1.0/24")))
            .collect();
        assert_eq!(not_in_subnet.len(), 1);
    }
}
