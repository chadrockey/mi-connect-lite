use std::fs;
use std::io::{self, ErrorKind};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use tonic::metadata::{Ascii, MetadataValue};

#[derive(Clone)]
pub(super) struct Target {
    pub(super) avd: String,
    pub(super) addr: SocketAddr,
    pub(super) authorization: MetadataValue<Ascii>,
    file: PathBuf,
    serial: u16,
}

fn value<'a>(data: &'a str, key: &str) -> Option<&'a str> {
    data.lines()
        .filter_map(|line| line.split_once('='))
        .find_map(|(name, v)| (name.trim() == key).then_some(v.trim()))
        .filter(|s| !s.is_empty())
}

fn port(s: &str) -> Option<u16> {
    s.bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| s.parse::<u16>().ok().filter(|&n| n != 0))
        .flatten()
}

fn read(path: &Path) -> io::Result<String> {
    let metadata = path.symlink_metadata()?;
    if !metadata.is_file() || metadata.len() > 1024 * 1024 {
        return Err(io::Error::other("invalid emulator descriptor"));
    }
    fs::read_to_string(path)
}

impl Target {
    pub(super) fn select(serial: &str) -> io::Result<Self> {
        #[cfg(target_os = "macos")]
        let base = PathBuf::from(
            std::env::var_os("HOME").ok_or_else(|| io::Error::other("HOME missing"))?,
        )
        .join("Library/Caches/TemporaryItems");
        #[cfg(target_os = "windows")]
        let base = std::env::temp_dir();
        Self::resolve(&base.join("avd/running"), serial)
    }

    fn resolve(dir: &Path, serial: &str) -> io::Result<Self> {
        let number = serial
            .strip_prefix("emulator-")
            .and_then(port)
            .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "expected emulator-PORT"))?;
        let mut selected = None;
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(pid) = name
                .to_str()
                .and_then(|v| v.strip_prefix("pid_"))
                .and_then(|v| v.strip_suffix(".ini"))
            else {
                continue;
            };
            if pid.is_empty() || !pid.bytes().all(|v| v.is_ascii_digit()) {
                continue;
            }
            let file = entry.path();
            let Ok(record) = read(&file) else { continue };
            if value(&record, "port.serial").and_then(port) != Some(number) {
                continue;
            }
            if selected.replace(file).is_some() {
                return Err(io::Error::other(
                    "multiple emulator records match the selected console port",
                ));
            }
        }
        let file = selected.ok_or_else(|| {
            io::Error::new(
                ErrorKind::NotFound,
                format!("no SDK gRPC registration for {serial}"),
            )
        })?;
        Self::load(file, number)
    }

    fn load(file: PathBuf, serial: u16) -> io::Result<Self> {
        let data = read(&file)?;
        if value(&data, "port.serial").and_then(port) != Some(serial) {
            return Err(io::Error::other("emulator registration changed"));
        }
        let avd = value(&data, "avd.id")
            .ok_or_else(|| io::Error::other("missing AVD identity"))?
            .to_owned();
        let grpc = value(&data, "grpc.port")
            .and_then(port)
            .ok_or_else(|| io::Error::other("missing emulator gRPC port"))?;
        if value(&data, "grpc.server_cert").is_some() {
            return Err(io::Error::new(
                ErrorKind::Unsupported,
                "only SDK loopback token authentication is supported",
            ));
        }
        let token = value(&data, "grpc.token").ok_or_else(|| {
            io::Error::new(
                ErrorKind::PermissionDenied,
                "selected emulator has no SDK gRPC token; use an authorized test AVD",
            )
        })?;
        let mut authorization = MetadataValue::try_from(format!("Bearer {token}"))
            .map_err(|_| io::Error::other("invalid emulator authorization metadata"))?;
        authorization.set_sensitive(true);
        Ok(Self {
            avd,
            addr: (Ipv4Addr::LOCALHOST, grpc).into(),
            file,
            serial,
            authorization,
        })
    }

    pub(super) fn verify(&self) -> io::Result<()> {
        let now = Self::load(self.file.clone(), self.serial)?;
        if now.avd != self.avd || now.addr != self.addr || now.authorization != self.authorization {
            return Err(io::Error::other(
                "selected emulator was replaced; attach again",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn matches_only_one_explicit_local_avd_and_rejects_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("pid_42.ini");
        let select = |serial| Target::resolve(dir.path(), serial);
        let descriptor = "avd.id=phone\nport.serial=5560\ngrpc.port=8797\n";
        fs::write(&file, descriptor).unwrap();
        assert!(select("emulator-5560").is_err());
        let valid = format!("{descriptor}grpc.token=example==\n");
        fs::write(&file, &valid).unwrap();
        for serial in [
            "emulator-5554",
            "5560",
            "example.org:5560",
            "emulator-+5560",
        ] {
            assert!(select(serial).is_err());
        }
        let avd = select("emulator-5560").unwrap();
        assert!(avd.authorization.is_sensitive());
        assert!(avd.addr.ip().is_loopback());
        assert_eq!(avd.addr.port(), 8797);
        avd.verify().unwrap();
        fs::write(dir.path().join("pid_43.ini"), &valid).unwrap();
        assert!(select("emulator-5560").is_err());
        fs::write(file, valid.replace("phone", "different")).unwrap();
        assert!(avd.verify().is_err());
    }
}
