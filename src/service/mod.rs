//!
//! Service Manager
//!
//! ref: https://rtc.datacentric.sg/docs/service.html

use self::{installer::InstallerBuilder, service_manager::ServiceManager};
use cfg_if::cfg_if;
use std::{env, path::Path};

pub const SERVICE_NAME: &str = "smartdns-rs";

mod installer;
mod service_manager;

pub use service_manager::ServiceStatus;

cfg_if! {
    if #[cfg(any(target_os = "linux", target_os = "android"))] {
        mod linux;
        use linux::create_service_definition;
        pub use linux::CONF_PATH;
    } else if #[cfg(target_os = "macos")] {
        mod macos;
        use self::macos::create_service_definition;
        pub use macos::CONF_PATH;
    } else if #[cfg(target_os = "windows")] {
        pub mod windows;
        use self::windows::create_service_definition;
        pub use self::windows::CONF_PATH;
    } else {
        unimplemented!();
    }
}

pub fn service_manager() -> std::io::Result<ServiceManager> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        create_service_definition().map(ServiceManager::from)
    }

    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        Ok(create_service_definition().into())
    }
}

impl InstallerBuilder {
    fn install_current_exe_to<P: AsRef<Path>>(self, path: P) -> Self {
        let cmd_path = path.as_ref();
        let current_exe =
            env::current_exe().unwrap_or_else(|e| panic!("failed to get current exe path: {e}"));

        if current_exe != cmd_path {
            self.add_item((current_exe, cmd_path))
        } else {
            self
        }
    }
}

#[cfg(test)]
mod tests {
    const SYSTEMD_UNIT: &str =
        include_str!("linux/systemd/files/lib/systemd/system/smartdns-rs.service");
    const DEBIAN_INITD: &str = include_str!("linux/initd/debian/files/etc/init.d/smartdns-rs");
    const OPENWRT_INITD: &str = include_str!("linux/initd/openwrt/files/etc/init.d/smartdns-rs");
    const OTHER_INITD: &str = include_str!("linux/initd/others/files/smartdns-rs");
    const OPENRC_INITD: &str = include_str!("linux/openrc/files/etc/init.d/smartdns-rs");

    #[test]
    fn test_systemd_unit_has_expected_service_definition() {
        assert!(SYSTEMD_UNIT.contains("[Unit]"));
        assert!(SYSTEMD_UNIT.contains("[Service]"));
        assert!(SYSTEMD_UNIT.contains("[Install]"));
        assert!(SYSTEMD_UNIT.contains("ExecStart=/usr/sbin/smartdns run -p /var/run/smartdns.pid"));
        assert!(SYSTEMD_UNIT.contains("WantedBy=multi-user.target"));
        assert!(SYSTEMD_UNIT.contains("Alias=smartdns-rs.service"));
    }

    #[test]
    fn test_initd_scripts_point_to_installed_binary() {
        for (name, script) in [
            ("debian", DEBIAN_INITD),
            ("openwrt", OPENWRT_INITD),
            ("others", OTHER_INITD),
            ("openrc", OPENRC_INITD),
        ] {
            assert!(
                script.contains("/usr/sbin/smartdns"),
                "{name} init script must use the installed binary path"
            );
            assert!(
                script.contains("/var/run/smartdns.pid"),
                "{name} init script must use the shared pid file"
            );
        }
    }

    #[test]
    fn test_initd_scripts_have_distro_specific_entrypoints() {
        assert_eq!(DEBIAN_INITD.lines().next(), Some("#!/bin/sh"));
        assert!(DEBIAN_INITD.contains("start-stop-daemon"));
        assert!(DEBIAN_INITD.contains("EXTRA_OPTS=\"run -c /etc/smartdns/smartdns.conf\""));

        assert_eq!(
            OPENWRT_INITD.lines().next(),
            Some("#!/bin/sh /etc/rc.common")
        );
        assert!(OPENWRT_INITD.contains("USE_PROCD=1"));
        assert!(OPENWRT_INITD.contains(
            "procd_set_param command /usr/sbin/smartdns run -c $SMARTDNS_CONF -p $SERVICE_PID_FILE"
        ));

        assert_eq!(OTHER_INITD.lines().next(), Some("#!/bin/sh"));
        assert!(OTHER_INITD.contains("SMARTDNS=/usr/sbin/smartdns"));
        assert!(OTHER_INITD.contains("$SMARTDNS \"$SMART_DNS_OPTS\""));
    }

    #[test]
    fn test_openrc_script_has_expected_service_definition() {
        assert_eq!(OPENRC_INITD.lines().next(), Some("#!/sbin/openrc-run"));
        assert!(OPENRC_INITD.contains("command=\"/usr/sbin/smartdns\""));
        assert!(OPENRC_INITD.contains(
            "command_args=\"run -c /etc/smartdns/smartdns.conf -p /var/run/smartdns.pid\""
        ));
        assert!(OPENRC_INITD.contains("command_background=true"));
        assert!(OPENRC_INITD.contains("pidfile=\"/var/run/smartdns.pid\""));
        assert!(OPENRC_INITD.contains("depend()"));
    }
}
