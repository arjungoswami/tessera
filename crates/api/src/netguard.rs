//! Keeping outbound requests away from internal networks.
//!
//! Tessera sends webhooks to URLs that clients give it. Without a check, a
//! client could point its webhook at an address inside our network (a cloud
//! metadata service, the database admin port, the Fedwire connection) and
//! have the server send requests there. This is known as server-side request
//! forgery (SSRF).
//!
//! So a webhook URL must use https, and its host must resolve only to public
//! addresses. The check runs when the URL is registered and again before
//! every delivery, because a DNS name can be changed to point somewhere else
//! later. The delivery then connects only to the addresses that passed the
//! check ([`resolve_webhook`]), so a name that answers differently a moment
//! later (DNS rebinding) cannot redirect it. Redirects are not followed. For
//! local demos and tests, `allow_private` turns the check off.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

fn public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    !(ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.is_documentation()
        || a == 0
        || (a == 100 && (64..128).contains(&b)) // carrier-grade NAT
        || (a == 198 && (b == 18 || b == 19)) // benchmarking
        || a >= 240)
}

fn public_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return public_v4(v4);
    }
    let s = ip.segments();
    let first = s[0];
    // NAT64 (64:ff9b::/96 and the local-use 64:ff9b:1::/48) and 6to4
    // (2002::/16) carry an IPv4 address inside; judge that address.
    if first == 0x64 && s[1] == 0xff9b {
        let [.., c, d] = s;
        return s[2] == 0 && public_v4(Ipv4Addr::from((u32::from(c) << 16) | u32::from(d)));
    }
    if first == 0x2002 {
        return public_v4(Ipv4Addr::from((u32::from(s[1]) << 16) | u32::from(s[2])));
    }
    !(ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || (first & 0xfe00) == 0xfc00 // unique local
        || (first & 0xffc0) == 0xfe80 // link local
        || first == 0x2001 && ip.segments()[1] == 0x0db8) // documentation
}

pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => public_v4(v4),
        IpAddr::V6(v6) => public_v6(v6),
    }
}

/// Check a webhook URL. Returns a plain explanation when it is not allowed.
pub async fn check_webhook_url(url: &str, allow_private: bool) -> Result<(), String> {
    resolve_webhook(url, allow_private).await.map(|_| ())
}

/// The host of a checked webhook URL and the public addresses it resolved
/// to. Connect only to these.
pub struct Pinned {
    pub host: String,
    pub addrs: Vec<SocketAddr>,
}

/// Check a webhook URL and return the addresses that passed, so the caller
/// can connect to exactly those. `None` when no pinning is needed (an IP
/// address in the URL, or `allow_private`).
pub async fn resolve_webhook(url: &str, allow_private: bool) -> Result<Option<Pinned>, String> {
    let parsed =
        reqwest::Url::parse(url).map_err(|_| "webhook_url is not a valid URL".to_owned())?;
    match parsed.scheme() {
        "https" => {}
        "http" if allow_private => {}
        _ => return Err("webhook_url must use https".into()),
    }
    if allow_private {
        return Ok(None);
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| "webhook_url has no host".to_owned())?;
    let port = parsed.port_or_known_default().unwrap_or(443);
    let (literal, addrs): (bool, Vec<SocketAddr>) =
        match host.trim_matches(['[', ']']).parse::<IpAddr>() {
            Ok(ip) => (true, vec![SocketAddr::new(ip, port)]),
            Err(_) => (
                false,
                tokio::net::lookup_host((host, port))
                    .await
                    .map_err(|_| format!("could not resolve {host}"))?
                    .collect(),
            ),
        };
    if addrs.is_empty() {
        return Err(format!("could not resolve {host}"));
    }
    if let Some(bad) = addrs.iter().find(|a| !is_public(a.ip())) {
        return Err(format!(
            "webhook_url must point to a public address; {host} resolves to {}",
            bad.ip()
        ));
    }
    Ok((!literal).then(|| Pinned {
        host: host.to_owned(),
        addrs,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_and_special_addresses_are_refused() {
        for ip in [
            "127.0.0.1",
            "10.0.0.5",
            "172.16.3.4",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "64:ff9b::a9fe:a9fe",
            "2002:7f00:1::1",
            "::1",
            "fd00::1",
            "fe80::1",
            "::ffff:127.0.0.1",
        ] {
            assert!(!is_public(ip.parse().expect("ip")), "{ip}");
        }
        for ip in ["8.8.8.8", "1.1.1.1", "2606:4700:4700::1111"] {
            assert!(is_public(ip.parse().expect("ip")), "{ip}");
        }
    }

    #[tokio::test]
    async fn webhook_urls() {
        assert!(check_webhook_url("http://example.com/hook", false)
            .await
            .is_err());
        assert!(check_webhook_url("https://127.0.0.1/hook", false)
            .await
            .is_err());
        assert!(check_webhook_url("https://[::1]/hook", false)
            .await
            .is_err());
        assert!(check_webhook_url("https://169.254.169.254/latest", false)
            .await
            .is_err());
        assert!(check_webhook_url("https://8.8.8.8/hook", false)
            .await
            .is_ok());
        assert!(check_webhook_url("http://127.0.0.1:9/hook", true)
            .await
            .is_ok());
        assert!(check_webhook_url("ftp://8.8.8.8/x", true).await.is_err());
    }
}
