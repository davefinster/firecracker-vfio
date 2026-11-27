// Copyright 2026 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::pci::PciSBDF;

/// Errors for device passthrough configuration.
#[derive(Debug, thiserror::Error, displaydoc::Display)]
pub enum DevicePassthroughConfigError {
    /// Duplicate device passthrough SBDF: {0}
    DuplicateSBDF(PciSBDF),
    /// Duplicate vfio-user socket: {0:?}
    DuplicateSocket(PathBuf),
    /// Invalid device passthrough SBDF: {0}
    InvalidSBDF(String),
    /// Exactly one of `sbdf` (a host PCI device) and `socket` (a vfio-user device) must be set
    InvalidBackend,
}

fn serialize_sbdf_as_str<S: Serializer>(
    sbdf: &Option<PciSBDF>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    // Serialize to string to present in a "0000:01:02.03" format
    match sbdf {
        Some(sbdf) => serializer.collect_str(sbdf),
        None => serializer.serialize_none(),
    }
}

fn deserialize_sbdf_from_str<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<PciSBDF>, D::Error> {
    let Some(s) = Option::<String>::deserialize(deserializer)? else {
        return Ok(None);
    };
    PciSBDF::new_from_str(&s).map(Some).ok_or_else(|| {
        serde::de::Error::custom(DevicePassthroughConfigError::InvalidSBDF(s.to_string()))
    })
}

/// Config for device passthrough
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DevicePassthroughConfig {
    /// ID of the device
    pub id: String,
    /// Host identifier for the PCI device, for a host device bound to `vfio-pci`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        serialize_with = "serialize_sbdf_as_str",
        deserialize_with = "deserialize_sbdf_from_str"
    )]
    pub sbdf: Option<PciSBDF>,
    /// Path to the UNIX socket a vfio-user server listens on, for a device emulated by another
    /// process.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub socket: Option<PathBuf>,
    /// For a vfio-user device: whether to ask the server for ioeventfds, so that writes to its
    /// doorbells signal it through KVM instead of trapping to Firecracker. On unless set to
    /// false, which servers that cannot answer the request need.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ioeventfds: Option<bool>,
}

/// Where a passthrough device comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassthroughBackend<'a> {
    /// A host PCI device bound to the kernel's `vfio-pci` driver.
    Kernel(PciSBDF),
    /// A device served by a vfio-user server listening on this socket.
    User(&'a Path),
}

impl std::fmt::Display for PassthroughBackend<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PassthroughBackend::Kernel(sbdf) => write!(f, "{sbdf}"),
            PassthroughBackend::User(socket) => write!(f, "vfio-user:{}", socket.display()),
        }
    }
}

impl DevicePassthroughConfig {
    /// Where the device comes from. Fails unless exactly one of `sbdf` and `socket` is set.
    pub fn backend(&self) -> Result<PassthroughBackend<'_>, DevicePassthroughConfigError> {
        match (&self.sbdf, &self.socket) {
            (Some(sbdf), None) => Ok(PassthroughBackend::Kernel(*sbdf)),
            (None, Some(socket)) => Ok(PassthroughBackend::User(socket)),
            _ => Err(DevicePassthroughConfigError::InvalidBackend),
        }
    }

    /// Whether the device is a vfio-user device.
    pub fn is_vfio_user(&self) -> bool {
        matches!(self.backend(), Ok(PassthroughBackend::User(_)))
    }

    /// Fails if `other` names the same host device or vfio-user socket.
    pub fn check_conflict(&self, other: &Self) -> Result<(), DevicePassthroughConfigError> {
        match (self.backend()?, other.backend()?) {
            (PassthroughBackend::Kernel(a), PassthroughBackend::Kernel(b)) if a == b => {
                Err(DevicePassthroughConfigError::DuplicateSBDF(a))
            }
            (PassthroughBackend::User(a), PassthroughBackend::User(b)) if a == b => Err(
                DevicePassthroughConfigError::DuplicateSocket(a.to_path_buf()),
            ),
            _ => Ok(()),
        }
    }
}

/// Configs for device passthrough
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DevicePassthroughConfigs {
    /// configs
    pub configs: Vec<DevicePassthroughConfig>,
}

impl DevicePassthroughConfigs {
    /// Add config to the set. Overwrite existing one if
    /// ids are same.
    pub fn add(
        &mut self,
        config: DevicePassthroughConfig,
    ) -> Result<(), DevicePassthroughConfigError> {
        config.backend()?;
        for existing in self.configs.iter().filter(|c| c.id != config.id) {
            config.check_conflict(existing)?;
        }
        if let Some(old_config) = self.configs.iter_mut().find(|b| b.id == config.id) {
            *old_config = config;
        } else {
            self.configs.push(config);
        }
        Ok(())
    }

    /// Whether any of the devices is a vfio-user device.
    pub fn has_vfio_user(&self) -> bool {
        self.configs
            .iter()
            .any(DevicePassthroughConfig::is_vfio_user)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kernel(id: &str, sbdf: PciSBDF) -> DevicePassthroughConfig {
        DevicePassthroughConfig {
            id: id.to_string(),
            sbdf: Some(sbdf),
            ..Default::default()
        }
    }

    fn user(id: &str, socket: &str) -> DevicePassthroughConfig {
        DevicePassthroughConfig {
            id: id.to_string(),
            socket: Some(PathBuf::from(socket)),
            ..Default::default()
        }
    }

    #[test]
    fn test_add_device_passthrough_config_and_overwrite() {
        let id1 = PciSBDF::new_from_str("01:00.0").unwrap();
        let id2 = PciSBDF::new_from_str("02:00.0").unwrap();

        let mut configs = DevicePassthroughConfigs::default();

        configs.add(kernel("dev0", id1)).unwrap();
        assert_eq!(configs.configs.len(), 1);
        assert_eq!(configs.configs[0].sbdf, Some(id1));

        configs.add(kernel("dev0", id2)).unwrap();
        assert_eq!(configs.configs.len(), 1);
        assert_eq!(configs.configs[0].sbdf, Some(id2));

        configs.add(kernel("dev1", id1)).unwrap();
        assert_eq!(configs.configs.len(), 2);
        assert_eq!(configs.configs[0].sbdf, Some(id2));
        assert_eq!(configs.configs[1].sbdf, Some(id1));

        configs.add(kernel("dev1", id2)).unwrap_err();
        assert_eq!(configs.configs.len(), 2);
        assert_eq!(configs.configs[0].sbdf, Some(id2));
        assert_eq!(configs.configs[1].sbdf, Some(id1));
        assert!(!configs.has_vfio_user());
    }

    #[test]
    fn test_add_vfio_user_config() {
        let id1 = PciSBDF::new_from_str("01:00.0").unwrap();
        let mut configs = DevicePassthroughConfigs::default();

        configs.add(user("dev0", "/tmp/a.sock")).unwrap();
        // Two vfio-user devices do not conflict with each other just by having no SBDF.
        configs.add(user("dev1", "/tmp/b.sock")).unwrap();
        configs.add(kernel("dev2", id1)).unwrap();
        assert_eq!(configs.configs.len(), 3);
        assert!(configs.has_vfio_user());

        // The same socket cannot serve two devices.
        let err = configs.add(user("dev3", "/tmp/a.sock")).unwrap_err();
        assert!(matches!(
            err,
            DevicePassthroughConfigError::DuplicateSocket(_)
        ));

        // A device can change from one kind to the other.
        configs.add(user("dev2", "/tmp/c.sock")).unwrap();
        assert_eq!(configs.configs[2].sbdf, None);
        assert_eq!(
            configs.configs[2].socket,
            Some(PathBuf::from("/tmp/c.sock"))
        );
    }

    #[test]
    fn test_backend_requires_exactly_one_source() {
        let id1 = PciSBDF::new_from_str("01:00.0").unwrap();
        let mut configs = DevicePassthroughConfigs::default();

        let neither = DevicePassthroughConfig {
            id: "dev0".to_string(),
            ..Default::default()
        };
        let both = DevicePassthroughConfig {
            sbdf: Some(id1),
            ..user("dev0", "/tmp/a.sock")
        };
        for config in [neither, both] {
            let err = configs.add(config).unwrap_err();
            assert!(matches!(err, DevicePassthroughConfigError::InvalidBackend));
        }
        assert!(configs.configs.is_empty());

        assert_eq!(
            kernel("dev0", id1).backend().unwrap(),
            PassthroughBackend::Kernel(id1)
        );
        assert_eq!(
            user("dev0", "/tmp/a.sock").backend().unwrap().to_string(),
            "vfio-user:/tmp/a.sock"
        );
    }

    #[test]
    fn test_serde() {
        let config: DevicePassthroughConfig =
            serde_json::from_str(r#"{"id": "dev0", "socket": "/tmp/a.sock"}"#).unwrap();
        assert_eq!(config, user("dev0", "/tmp/a.sock"));
        assert_eq!(
            serde_json::to_string(&config).unwrap(),
            r#"{"id":"dev0","socket":"/tmp/a.sock"}"#
        );

        let config: DevicePassthroughConfig =
            serde_json::from_str(r#"{"id": "dev0", "sbdf": "01:02.3"}"#).unwrap();
        assert_eq!(config.sbdf, Some(PciSBDF::new(0, 1, 2, 3)));
        assert_eq!(
            serde_json::to_string(&config).unwrap(),
            r#"{"id":"dev0","sbdf":"0000:01:02.3"}"#
        );

        serde_json::from_str::<DevicePassthroughConfig>(r#"{"id": "dev0", "sbdf": "nope"}"#)
            .unwrap_err();
    }
}
