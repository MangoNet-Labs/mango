// Copyright (c) MangoNet Labs Ltd.
// SPDX-License-Identifier: Apache-2.0

//! Admission checks for the isolated five-guest rehearsal network.

use std::net::Ipv4Addr;

#[cfg(target_os = "linux")]
use {
    anyhow::{ensure, Context},
    std::{fs, process::Command},
};

pub(super) const FULLNODE_IP: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 15);

pub(super) fn is_guest_ip(ip: Ipv4Addr) -> bool {
    matches!(ip.octets(), [192, 0, 2, 11..=15])
}

#[cfg(target_os = "linux")]
fn ip_output(arguments: &[&str]) -> anyhow::Result<String> {
    let result = Command::new("/bin/ip")
        .env_clear()
        .env("LC_ALL", "C")
        .arg("-o")
        .args(arguments)
        .output()
        .context("could not inspect the Linux guest network")?;
    ensure!(result.status.success(), "ip exited with {}", result.status);
    ensure!(
        result.stdout.len() <= 32 * 1024,
        "unexpectedly large guest network inventory"
    );
    String::from_utf8(result.stdout).context("invalid ip output")
}

#[cfg(target_os = "linux")]
fn validate_addresses(output: &str, expected: &str) -> anyhow::Result<()> {
    let mut lines = output.lines();
    let line = lines.next().context("missing guest address")?;
    ensure!(
        lines.next().is_none(),
        "guest must have exactly one static IPv4 address"
    );
    let fields: Vec<_> = line.split_ascii_whitespace().collect();
    let cidr = format!("{expected}/24");
    ensure!(
        matches!(fields.as_slice(), [index, "eth0", "inet", address, tail @ ..]
            if index.strip_suffix(':').and_then(|index| index.parse::<u32>().ok()).is_some()
                && *address == cidr && tail.windows(2).any(|pair| pair == ["scope", "global"])),
        "guest address does not match the expected /24"
    );
    Ok(())
}

#[cfg(target_os = "linux")]
fn validate_ipv4_routes(main: &str, all: &str, expected: &str) -> anyhow::Result<()> {
    let link_route = format!("192.0.2.0/24 dev eth0 proto kernel scope link src {expected}");
    let link_route_explicit =
        format!("192.0.2.0/24 dev eth0 table main proto kernel scope link src {expected}");
    ensure!(
        main.trim() == link_route || main.trim() == link_route_explicit,
        "guest must have only the directly attached IPv4 subnet route"
    );
    let mut has_link_route = false;
    let mut has_local_address = false;
    for line in all.lines().map(str::trim) {
        if line == link_route || line == link_route_explicit {
            ensure!(!has_link_route, "guest has duplicate subnet routes");
            has_link_route = true;
            continue;
        }
        let fields: Vec<_> = line.split_ascii_whitespace().collect();
        match fields.as_slice() {
            ["local", address, "dev", "eth0", "table", "local", "proto", "kernel", "scope", "host", "src", source]
                if *address == expected && *source == expected =>
            {
                ensure!(!has_local_address, "guest has duplicate local addresses");
                has_local_address = true;
            }
            ["broadcast", "192.0.2.0" | "192.0.2.255", "dev", "eth0", "table", "local", "proto", "kernel", "scope", "link", "src", source]
                if *source == expected => {}
            ["local", "127.0.0.0/8" | "127.0.0.1", "dev", "lo", "table", "local", "proto", "kernel", "scope", "host", "src", "127.0.0.1"] =>
                {}
            ["broadcast", "127.0.0.0" | "127.255.255.255", "dev", "lo", "table", "local", "proto", "kernel", "scope", "link", "src", "127.0.0.1"] =>
                {}
            _ => anyhow::bail!("guest has an external or unexpected IPv4 route"),
        }
    }
    ensure!(
        has_link_route && has_local_address,
        "guest route inventory is incomplete"
    );
    Ok(())
}

#[cfg(target_os = "linux")]
fn validate_ipv6_routes(output: &str) -> anyhow::Result<()> {
    for line in output.lines() {
        let fields: Vec<_> = line.split_ascii_whitespace().collect();
        ensure!(
            matches!(
                fields.as_slice(),
                [
                    "local",
                    "::1" | "::1/128",
                    "dev",
                    "lo",
                    "table",
                    "local",
                    "proto",
                    "kernel",
                    "metric",
                    "0",
                    "pref",
                    "medium"
                ]
            ),
            "guest must have no IPv6 route beyond loopback"
        );
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub(super) fn validate_namespace(expected: Ipv4Addr) -> anyhow::Result<()> {
    ensure!(is_guest_ip(expected), "unassigned rehearsal guest IP");
    let mut interfaces = fs::read_dir("/sys/class/net")?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<std::io::Result<Vec<_>>>()?;
    interfaces.sort();
    ensure!(
        interfaces == ["eth0", "lo"]
            && fs::read_to_string("/sys/class/net/lo/type")?.trim() == "772"
            && fs::read_to_string("/sys/class/net/eth0/type")?.trim() == "1"
            && fs::read_link("/sys/class/net/eth0/device/driver")?.ends_with("virtio_net"),
        "guest requires a loopback and one virtio Ethernet interface"
    );
    let expected = expected.to_string();
    validate_addresses(&ip_output(&["address", "show", "dev", "eth0"])?, &expected)?;
    validate_ipv4_routes(
        &ip_output(&["-4", "route", "show", "table", "main"])?,
        &ip_output(&["-4", "route", "show", "table", "all"])?,
        &expected,
    )?;
    validate_ipv6_routes(&ip_output(&["-6", "route", "show", "table", "all"])?)?;
    ensure!(
        fs::read_to_string("/proc/sys/net/ipv4/ip_forward")?.trim() == "0",
        "guest must not forward routed traffic"
    );
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub(super) fn validate_namespace(_: Ipv4Addr) -> anyhow::Result<()> {
    anyhow::bail!("guest rehearsal networking needs Linux")
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn local_pq_guest_addresses_must_match_the_requested_ipv4_cidr() {
        let expected = "192.0.2.11";
        let address = "2: eth0 inet 192.0.2.11/24 scope global eth0\\ valid_lft forever";
        validate_addresses(address, expected).unwrap();
        assert!(validate_addresses(address, "192.0.2.12").is_err());
        assert!(validate_addresses(&address.replace("/24", "/25"), expected).is_err());
        let extra = format!("{address}\n2: eth0 inet6 fe80::1/64 scope link");
        assert!(validate_addresses(&extra, expected).is_err());
    }

    #[test]
    fn local_pq_guest_routes_reject_default_external_and_policy_routes() {
        let expected = "192.0.2.11";
        let main = "192.0.2.0/24 dev eth0 proto kernel scope link src 192.0.2.11";
        let all = format!(
            "{main}\nlocal 192.0.2.11 dev eth0 table local proto kernel scope host src 192.0.2.11"
        );
        validate_ipv4_routes(main, &all, expected).unwrap();
        for extra in [
            "default via 192.0.2.1 dev eth0",
            "198.51.100.0/24 dev eth0",
            "192.0.2.0/24 dev eth0 table 42 proto kernel scope link src 192.0.2.11",
            "local 198.51.100.1 dev lo table local proto kernel scope host src 127.0.0.1",
        ] {
            assert!(validate_ipv4_routes(main, &format!("{all}\n{extra}"), expected).is_err());
        }
        validate_ipv6_routes("").unwrap();
        assert!(validate_ipv6_routes("default via fe80::1 dev eth0").is_err());
    }
}
