use super::{
    SERVICE_NAME,
    installer::{InstallStrategy::*, Installer, UninstallStrategy::*},
    service_manager::{ServiceCommand, ServiceCommands, ServiceDefinition},
};

pub const BIN_PATH: &str = "/usr/sbin/smartdns";
pub const CONF_DIR: &str = "/etc/smartdns";
pub const CONF_PATH: &str = "/etc/smartdns/smartdns.conf";

mod initd;
mod openrc;
mod systemd;

#[inline]
pub fn create_service_definition() -> std::io::Result<ServiceDefinition> {
    if detect::is_systemd() {
        Ok(systemd::create_service_definition())
    } else if detect::is_openrc() {
        Ok(openrc::create_service_definition())
    } else if detect::is_initd() {
        Ok(initd::create_service_definition())
    } else {
        // 既没有 systemd、OpenRC 也没有 /etc/init.d（常见于精简容器、非主流 init）。
        // 直接返回错误，让 `smartdns service install` 打印可读信息，
        // 而不是在这里 panic 出一段 backtrace。
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "no supported service manager found (systemd, OpenRC or sysvinit); \
             configure smartdns-rs to start on boot manually",
        ))
    }
}

mod detect {
    pub use super::initd::is_initd;
    pub use super::openrc::is_openrc;
    pub use super::systemd::is_systemd;
    pub use crate::infra::os_release;
}
