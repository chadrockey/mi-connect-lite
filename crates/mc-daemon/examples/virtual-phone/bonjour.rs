use std::io;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use mc_proto::did::DidShort;
use mc_proto::discovery::{
    ADVERTISED_PORT, Advert, MEDIUM_TYPE_OBSERVED, PHONE_MAGIC, SERVICE_TYPE_SHORT, TxtRecord,
};

type Phone = (DidShort, String, u16);

fn local_dns() -> Command {
    let mut command = Command::new("/usr/bin/dns-sd");
    command.arg("-lo").stdin(Stdio::null());
    command
}

pub(super) struct Registration(Child);

impl Registration {
    pub(super) fn start(did: DidShort, name: &str, port: u16) -> io::Result<Self> {
        let txt = TxtRecord {
            advert: Some(Advert::synthetic(did, [0; 2], name, port)),
            medium_type: Some(MEDIUM_TYPE_OBSERVED),
            capability_hash: Some(64),
            timestamp_ms: Some(mc_daemon::now_millis()),
            ..TxtRecord::default()
        };
        let mut command = local_dns();
        command.args([
            "-P",
            &did.to_text(),
            SERVICE_TYPE_SHORT,
            "local.",
            &ADVERTISED_PORT.to_string(),
            &format!("{}.", did.mdns_hostname()),
            "127.0.0.1",
        ]);
        for (key, value) in txt.entries() {
            let field = format!("{key}={value}");
            if field.len() > 255 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "phone name too long for Bonjour",
                ));
            }
            command.arg(field);
        }
        let mut registration = Self(command.stdout(Stdio::null()).spawn()?);
        if resolve(did)? != Some((did, name.to_owned(), port))
            || registration.0.try_wait()?.is_some()
        {
            return Err(io::Error::other("local Bonjour registration failed"));
        }
        Ok(registration)
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn query(args: &[&str]) -> io::Result<String> {
    let output = local_dns().args(["-m", "-t", "1"]).args(args).output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "dns-sd failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

pub(super) fn discover() -> io::Result<Vec<Phone>> {
    let deadline = Instant::now() + Duration::from_secs(6);
    let mut phones = Vec::new();
    let browse = query(&["-B", SERVICE_TYPE_SHORT, "local."])?;
    for line in browse.lines() {
        if Instant::now() >= deadline {
            break;
        }
        let fields: Vec<_> = line.split_whitespace().collect();
        if let [_, "Add", _, "-1", "local.", _, instance] = fields.as_slice()
            && let Ok(did) = DidShort::parse(instance)
            && !phones.iter().any(|(id, _, _)| *id == did)
            && let Some(phone) = resolve(did)?
        {
            phones.push(phone);
        }
    }
    Ok(phones)
}

fn resolve(did: DidShort) -> io::Result<Option<Phone>> {
    let host = format!("{}.", did.mdns_hostname());
    let service = query(&["-L", &did.to_text(), SERVICE_TYPE_SHORT, "local."])?;
    let target = format!(
        "{}. can be reached at {host}:{ADVERTISED_PORT} (interface -1)",
        did.mdns_instance()
    );
    if !service.contains(&target) {
        return Ok(None);
    }
    let mut txt = TxtRecord::default();
    for field in service.split_whitespace() {
        if let Some((key, value)) = field.split_once('=') {
            txt.insert(key, value);
        }
    }
    let Some(advert) = txt.advert else {
        return Ok(None);
    };
    if !advert.as_bytes().starts_with(&PHONE_MAGIC)
        || advert.device_id() != did
        || advert.account_hash() != [0; 2]
    {
        return Ok(None);
    }
    let (Some(port), Some(name)) = (advert.link_port(), advert.model_name()) else {
        return Ok(None);
    };
    let addresses = query(&["-G", "v4", &host])?;
    if addresses.lines().any(|line| {
        let fields: Vec<_> = line.split_whitespace().collect();
        matches!(fields.as_slice(), [_, "Add", _, "-1", owner, "127.0.0.1", _] if *owner == host)
    }) {
        return Ok(Some((did, name.to_owned(), port)));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, UdpSocket};

    #[test]
    fn registers_resolves_and_withdraws_on_loopback() -> io::Result<()> {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))?;
        let port = socket.local_addr()?.port();
        let did = DidShort::from_bytes(std::process::id().to_be_bytes());
        let name = "Android Emulator";
        let registration = Registration::start(did, name, port)?;
        assert!(discover()?.contains(&(did, name.to_owned(), port)));
        drop(registration);
        assert!(discover()?.iter().all(|(id, _, _)| *id != did));
        Ok(())
    }
}
