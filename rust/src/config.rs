use std::{
    collections::HashSet,
    env,
    net::{IpAddr, Ipv4Addr, SocketAddr},
};

use crate::origin_guard::{AccessPolicy, parse_allowed_origins};

const DEFAULT_PORT: u16 = 3000;
const LOOPBACK_BIND: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
const ALL_INTERFACES_BIND: IpAddr = IpAddr::V4(Ipv4Addr::UNSPECIFIED);

#[derive(Clone, Debug)]
pub struct ServerConfig {
    pub addr: SocketAddr,
    pub port: u16,
    pub explicit_host: Option<String>,
    pub policy: AccessPolicy,
}

impl ServerConfig {
    pub fn from_env() -> Result<Self, String> {
        let hosts = env::var("CAREER_OPS_WEB_ALLOWED_HOSTS").ok();
        let origins = env::var("CAREER_OPS_ALLOWED_ORIGINS").ok();
        let port = env::var("PORT").ok();
        let args: Vec<String> = env::args().skip(1).collect();
        Self::from_values_and_args(hosts.as_deref(), origins.as_deref(), port.as_deref(), &args)
    }

    pub fn from_values(
        allowed_hosts: Option<&str>,
        allowed_origins: Option<&str>,
        port: Option<&str>,
    ) -> Result<Self, String> {
        Self::from_values_and_args(allowed_hosts, allowed_origins, port, &[])
    }

    pub fn from_values_and_args(
        allowed_hosts: Option<&str>,
        allowed_origins: Option<&str>,
        env_port: Option<&str>,
        args: &[String],
    ) -> Result<Self, String> {
        let (arg_port, explicit_host) = parse_server_args(args)?;
        let hosts = parse_allowed_hosts(allowed_hosts);
        validate_allowed_hosts(&hosts)?;

        let port = match arg_port {
            Some(port) => port,
            None => match env_port.filter(|value| !value.trim().is_empty()) {
                Some(value) => value.trim().parse::<u16>().map_err(|_| {
                    format!("PORT must be an integer from 0 to 65535, got {value:?}")
                })?,
                None => DEFAULT_PORT,
            },
        };

        let bind_ip = resolve_bind_ip(&hosts);
        Ok(Self {
            addr: SocketAddr::new(bind_ip, port),
            port,
            explicit_host,
            policy: AccessPolicy::new(hosts, parse_allowed_origins(allowed_origins)),
        })
    }
}

fn parse_server_args(args: &[String]) -> Result<(Option<u16>, Option<String>), String> {
    let mut port = None;
    let mut host = None;
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--port" || arg == "-p" {
            i += 1;
            let value = args
                .get(i)
                .ok_or_else(|| "--port requires an integer value from 0 to 65535".to_owned())?;
            port = Some(parse_port(value)?);
        } else if let Some(value) = arg.strip_prefix("--port=") {
            port = Some(parse_port(value)?);
        } else if arg == "--hostname" || arg == "--host" || arg == "-H" {
            i += 1;
            let value = args
                .get(i)
                .ok_or_else(|| format!("{arg} requires a hostname or IP address"))?;
            host = Some(validate_explicit_host(value)?);
        } else if let Some(value) = arg
            .strip_prefix("--hostname=")
            .or_else(|| arg.strip_prefix("--host="))
        {
            host = Some(validate_explicit_host(value)?);
        } else if let Some(value) = arg.strip_prefix("-H") {
            host = Some(validate_explicit_host(
                value.strip_prefix('=').unwrap_or(value),
            )?);
        } else if let Some(value) = arg.strip_prefix("-p") {
            port = Some(parse_port(value.strip_prefix('=').unwrap_or(value))?);
        } else {
            return Err(format!("unknown server argument {arg:?}"));
        }
        i += 1;
    }
    Ok((port, host))
}

fn parse_port(value: &str) -> Result<u16, String> {
    value
        .trim()
        .parse::<u16>()
        .map_err(|_| format!("port must be an integer from 0 to 65535, got {value:?}"))
}

fn validate_explicit_host(value: &str) -> Result<String, String> {
    let host = value.trim();
    if host.is_empty() {
        return Err("hostname cannot be empty".into());
    }
    let bare = host
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(host);
    if bare.parse::<IpAddr>().is_ok() || is_plausible_hostname(&bare.to_lowercase()) {
        return Ok(bare.to_owned());
    }
    Err(format!(
        "invalid hostname {value:?}; expected a hostname or IP address"
    ))
}

fn parse_allowed_hosts(value: Option<&str>) -> HashSet<String> {
    value
        .unwrap_or_default()
        .split(|c: char| c.is_whitespace() || c == ',')
        .map(crate::origin_guard::normalize_host)
        .filter(|host| !host.is_empty())
        .collect()
}

fn validate_allowed_hosts(hosts: &HashSet<String>) -> Result<(), String> {
    const SWITCH_LIKE: &[&str] = &[
        "on", "off", "true", "false", "yes", "no", "0", "1", "none", "all", "enable", "enabled",
        "disable", "disabled",
    ];

    for host in hosts {
        if SWITCH_LIKE.contains(&host.as_str()) {
            return Err(format!(
                "CAREER_OPS_WEB_ALLOWED_HOSTS={host:?} is not a switch; unset it to stay on loopback or name the hosts that should reach the server"
            ));
        }
        if host == "0.0.0.0"
            || host == "::"
            || (host.contains(':') && host.chars().all(|c| c == '0' || c == ':'))
        {
            return Err(format!(
                "CAREER_OPS_WEB_ALLOWED_HOSTS contains {host:?}, which names every interface and cannot identify an allowed client host"
            ));
        }
        if host == "http" || host == "https" {
            return Err(
                "CAREER_OPS_WEB_ALLOWED_HOSTS takes hosts, not URLs; write the host alone".into(),
            );
        }

        if let Ok(ip) = host.parse::<IpAddr>() {
            if is_unscoped_link_local(ip) {
                return Err(format!(
                    "CAREER_OPS_WEB_ALLOWED_HOSTS contains the unscoped link-local address {host:?}"
                ));
            }
            if is_non_unicast(ip) {
                return Err(format!(
                    "CAREER_OPS_WEB_ALLOWED_HOSTS contains {host:?}, which is not a unicast address"
                ));
            }
            continue;
        }

        if !is_plausible_hostname(host) {
            return Err(format!(
                "CAREER_OPS_WEB_ALLOWED_HOSTS contains {host:?}, which is not a hostname or IP address"
            ));
        }
    }
    Ok(())
}

fn is_unscoped_link_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V6(address) => address.segments()[0] & 0xffc0 == 0xfe80,
        IpAddr::V4(_) => false,
    }
}

fn is_non_unicast(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(address) => {
            let first = address.octets()[0];
            (224..=239).contains(&first) || address == Ipv4Addr::BROADCAST
        }
        IpAddr::V6(address) => address.is_multicast(),
    }
}

fn is_plausible_hostname(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 || host.contains('%') {
        return false;
    }
    let without_root_dot = host.strip_suffix('.').unwrap_or(host);
    let labels: Vec<&str> = without_root_dot.split('.').collect();
    if labels.is_empty() {
        return false;
    }
    for label in &labels {
        if label.is_empty() || label.len() > 63 {
            return false;
        }
        let bytes = label.as_bytes();
        if !bytes[0].is_ascii_alphanumeric()
            || !bytes[bytes.len() - 1].is_ascii_alphanumeric()
            || !bytes
                .iter()
                .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
        {
            return false;
        }
    }
    !labels
        .last()
        .is_some_and(|label| label.bytes().all(|byte| byte.is_ascii_digit()))
}

fn is_loopback(host: &str) -> bool {
    if host == "localhost" || host == "::1" {
        return true;
    }
    let Some(rest) = host.strip_prefix("127.") else {
        return false;
    };
    let octets: Vec<&str> = rest.split('.').collect();
    octets.len() == 3
        && octets.iter().all(|part| {
            !part.is_empty() && part.len() <= 3 && part.bytes().all(|b| b.is_ascii_digit())
        })
}

fn resolve_bind_ip(hosts: &HashSet<String>) -> IpAddr {
    let reachable: Vec<&String> = hosts.iter().filter(|host| !is_loopback(host)).collect();
    if reachable.is_empty() {
        return LOOPBACK_BIND;
    }
    let loopback_also_named = reachable.len() != hosts.len();
    if !loopback_also_named
        && reachable.len() == 1
        && let Ok(ip) = reachable[0].parse::<IpAddr>()
    {
        return ip;
    }
    ALL_INTERFACES_BIND
}

#[cfg(test)]
mod tests {
    use super::{ServerConfig, is_loopback, is_plausible_hostname};

    #[test]
    fn loopback_recognizes_the_same_host_forms_as_the_legacy_guard() {
        assert!(is_loopback("localhost"));
        assert!(is_loopback("127.17.2.9"));
        // The legacy implementation uses a digit-only address pattern rather
        // than parsing octet ranges, so keep its accepted host set identical.
        assert!(is_loopback("127.999.999.999"));
        assert!(is_loopback("::1"));
        assert!(!is_loopback("127.0.0.1.example"));
        assert!(!is_loopback("127.1000.0.1"));
    }

    #[test]
    fn hostname_validation_rejects_bad_labels_and_numeric_tlds() {
        assert!(is_plausible_hostname("nas.local"));
        assert!(is_plausible_hostname("example.com."));
        assert!(!is_plausible_hostname("bad..host"));
        assert!(!is_plausible_hostname("10.0.0.999"));
    }

    #[test]
    fn server_flags_override_the_environment_port_and_select_a_bind_host() {
        let args = ["-p".to_owned(), "4100".to_owned(), "-Hlocalhost".to_owned()];
        let config = ServerConfig::from_values_and_args(None, None, Some("3000"), &args).unwrap();
        assert_eq!(config.port, 4100);
        assert_eq!(config.addr.to_string(), "127.0.0.1:4100");
        assert_eq!(config.explicit_host.as_deref(), Some("localhost"));

        let args = [
            "--port=4200".to_owned(),
            "--hostname".to_owned(),
            "[::1]".to_owned(),
        ];
        let config = ServerConfig::from_values_and_args(None, None, None, &args).unwrap();
        assert_eq!(config.port, 4200);
        assert_eq!(config.explicit_host.as_deref(), Some("::1"));
    }

    #[test]
    fn malformed_server_flags_fail_before_binding() {
        for args in [
            vec!["--port".to_owned()],
            vec!["-pnope".to_owned()],
            vec!["--host".to_owned(), "bad..host".to_owned()],
            vec!["--unknown".to_owned()],
        ] {
            assert!(ServerConfig::from_values_and_args(None, None, None, &args).is_err());
        }
    }
}
