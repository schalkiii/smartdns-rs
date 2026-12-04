//!
//! OpenRC

use std::{io, path::Path};

use super::*;

pub const SERVICE_FILE_PATH: &str = "/etc/init.d/smartdns-rs";
pub const SERVICE_FILE: &str = include_str!("files/etc/init.d/smartdns-rs");

const SERVICE_CTL: &str = "rc-service";
const SERVICE_UPDATE: &str = "rc-update";
const OPENRC_RUN: &str = "/sbin/openrc-run";
const OPENRC_RUN_DIR: &str = "/run/openrc";

#[inline]
pub fn create_service_definition() -> ServiceDefinition {
    let installer = Installer::builder()
        .install_current_exe_to(BIN_PATH)
        .add_item((CONF_DIR, RemoveIfEmpty))
        .add_item((CONF_PATH, crate::DEFAULT_CONF, 0o644, Preserve, Keep))
        .add_item((SERVICE_FILE_PATH, SERVICE_FILE, 0o755))
        .add_item((
            std::path::PathBuf::from(CONF_DIR).join("managed"),
            RemoveIfEmpty,
        ))
        .build();

    let commands = ServiceCommands {
        install: Some(ServiceCommand {
            program: SERVICE_UPDATE.into(),
            args: vec!["add".into(), SERVICE_NAME.into(), "default".into()],
        }),
        uninstall: Some(ServiceCommand {
            program: SERVICE_UPDATE.into(),
            args: vec!["del".into(), SERVICE_NAME.into(), "default".into()],
        }),
        start: ServiceCommand {
            program: SERVICE_CTL.into(),
            args: vec![SERVICE_NAME.into(), "start".into()],
        },
        stop: ServiceCommand {
            program: SERVICE_CTL.into(),
            args: vec![SERVICE_NAME.into(), "stop".into()],
        },
        restart: Some(ServiceCommand {
            program: SERVICE_CTL.into(),
            args: vec![SERVICE_NAME.into(), "restart".into()],
        }),
        status: Some(ServiceCommand {
            program: SERVICE_CTL.into(),
            args: vec![SERVICE_NAME.into(), "status".into()],
        }),
    };

    ServiceDefinition::new(crate::NAME.to_string(), installer, commands)
}

pub fn is_openrc() -> bool {
    match which::which(SERVICE_CTL) {
        Ok(_) => Ok(Path::new(OPENRC_RUN).exists() || Path::new(OPENRC_RUN_DIR).exists()),
        Err(which::Error::CannotFindBinaryPath) => Ok(false),
        Err(x) => Err(io::Error::other(x)),
    }
    .unwrap_or_default()
}
