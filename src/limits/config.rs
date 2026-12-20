//! The limits' settings, read through [`crate::settings`]: a value that is
//! set but can't be read stops startup with an error naming the variable.

use std::{net::IpAddr, time::Duration};

use crate::settings::{BadSetting, Vars};
use ipnet::IpNet;

/// Whether local, unforwarded requests are limited (`RATE_LIMIT_LOCAL`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalMode {
    Exempt,
    Limit,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    /// `TRUSTED_PROXIES`: peers whose `X-Forwarded-For` is believed.
    pub trusted_proxies: Vec<IpNet>,
    /// `RATE_LIMIT_LOCAL`.
    pub local: LocalMode,
    /// `GUEST_RPS`: requests a second per client, sustained.
    pub guest_rps: f64,
    /// `GUEST_BURST`: requests a client may make at once.
    pub guest_burst: u32,
    /// `GLOBAL_RPS`: requests a second across every limited client.
    pub global_rps: f64,
    /// `GLOBAL_BURST`.
    pub global_burst: u32,
    /// `GUEST_STREAM_FACTOR`: a stream's pace as a multiple of its file's
    /// average bit rate.
    pub stream_factor: f64,
    /// `GUEST_STREAM_BURST`: how much playback a stream sends at full speed
    /// before pacing starts.
    pub stream_burst: Duration,
    /// `GUEST_FALLBACK_RATE`, bytes a second: the bit rate assumed for photos
    /// and for videos whose bit rate isn't known yet.
    pub fallback_rate: f64,
    /// `GUEST_STREAMS`: concurrent file streams per client.
    pub streams: usize,
    /// `GUEST_BANDWIDTH_CEILING`, bytes a second, across all limited clients.
    pub ceiling: f64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            trusted_proxies: Vec::new(),
            local: LocalMode::Exempt,
            guest_rps: 10.0,
            guest_burst: 240,
            global_rps: 50.0,
            global_burst: 1000,
            stream_factor: 2.0,
            stream_burst: Duration::from_secs(20),
            fallback_rate: 20e6 / 8.0,
            streams: 2,
            ceiling: 20.0 * 1024.0 * 1024.0,
        }
    }
}

impl Config {
    /// Reads every setting; unset (or blank) means the default.
    pub fn from_vars(vars: &Vars<'_>) -> Result<Config, BadSetting> {
        let d = Config::default();
        Ok(Config {
            trusted_proxies: vars.get("TRUSTED_PROXIES", d.trusted_proxies, parse_cidrs)?,
            local: vars.get("RATE_LIMIT_LOCAL", d.local, |v| {
                match v.to_ascii_lowercase().as_str() {
                    "exempt" => Ok(LocalMode::Exempt),
                    "limit" => Ok(LocalMode::Limit),
                    _ => Err("expected `exempt` or `limit`".into()),
                }
            })?,
            guest_rps: vars.get("GUEST_RPS", d.guest_rps, positive)?,
            guest_burst: vars.count("GUEST_BURST", d.guest_burst)?,
            global_rps: vars.get("GLOBAL_RPS", d.global_rps, positive)?,
            global_burst: vars.count("GLOBAL_BURST", d.global_burst)?,
            stream_factor: vars.get("GUEST_STREAM_FACTOR", d.stream_factor, positive)?,
            stream_burst: vars.duration(
                "GUEST_STREAM_BURST",
                d.stream_burst,
                Duration::from_millis(1),
                Duration::MAX,
            )?,
            fallback_rate: vars.get("GUEST_FALLBACK_RATE", d.fallback_rate, parse_rate)?,
            streams: vars.count("GUEST_STREAMS", d.streams)?,
            ceiling: vars.get("GUEST_BANDWIDTH_CEILING", d.ceiling, parse_rate)?,
        })
    }
}

/// Networks (`10.0.0.0/8`) or single addresses, comma separated.
fn parse_cidrs(v: &str) -> Result<Vec<IpNet>, String> {
    v.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            s.parse::<IpNet>()
                .map(|n| n.trunc())
                .or_else(|_| s.parse().map(|ip: IpAddr| IpNet::from(ip.to_canonical())))
                .map_err(|_| format!("{s:?}: not an IP address or CIDR"))
        })
        .collect()
}

/// A finite number above zero.
fn positive(v: &str) -> Result<f64, String> {
    match v.parse::<f64>() {
        Ok(n) if n.is_finite() && n > 0.0 => Ok(n),
        _ => Err("expected a number above zero".into()),
    }
}

/// Splits `20Mbit` into `(20.0, "Mbit")`.
fn number_and_unit(v: &str) -> Result<(f64, &str), String> {
    let end = v
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(v.len());
    let (number, unit) = v.split_at(end);
    let number: f64 = number
        .parse()
        .map_err(|_| "expected a number followed by a unit".to_owned())?;
    if !number.is_finite() || number <= 0.0 {
        return Err("expected a number above zero".into());
    }
    Ok((number, unit.trim()))
}

/// A rate, in bytes a second. Bits: `bit`, `kbit`, `Mbit`, `Gbit` (powers of
/// 1000). Bytes: `B`, `kB`, `MB`, `GB` (powers of 1000) and `KiB`, `MiB`, `GiB`
/// (powers of 1024). An optional `/s` or `ps` may follow. Bit units are
/// spelled out, so `Mbit` and `MB` can't be confused; a bare number is refused.
pub fn parse_rate(v: &str) -> Result<f64, String> {
    let (n, unit) = number_and_unit(v)?;
    let unit = unit
        .strip_suffix("/s")
        .or_else(|| unit.strip_suffix("ps"))
        .unwrap_or(unit);
    let bytes = match unit.to_ascii_lowercase().as_str() {
        "bit" => n / 8.0,
        "kbit" => n * 1e3 / 8.0,
        "mbit" => n * 1e6 / 8.0,
        "gbit" => n * 1e9 / 8.0,
        "b" => n,
        "kb" => n * 1e3,
        "mb" => n * 1e6,
        "gb" => n * 1e9,
        "kib" => n * 1024.0,
        "mib" => n * 1024.0 * 1024.0,
        "gib" => n * 1024.0 * 1024.0 * 1024.0,
        "" => return Err("missing unit: use e.g. 20Mbit or 20MiB".into()),
        _ => {
            return Err(format!(
                "unknown unit {unit:?}: use bit, kbit, Mbit, Gbit, B, kB, MB, GB, KiB, MiB or GiB"
            ));
        }
    };
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(pairs: &[(&str, &str)]) -> Result<Config, BadSetting> {
        Config::from_vars(&Vars::from_pairs(pairs))
    }

    #[test]
    fn unset_means_the_documented_defaults() {
        let c = with(&[]).unwrap();
        assert_eq!(c, Config::default());
        assert_eq!(c.guest_rps, 10.0);
        assert_eq!(c.guest_burst, 240);
        assert_eq!(c.global_rps, 50.0);
        assert_eq!(c.global_burst, 1000);
        assert_eq!(c.stream_factor, 2.0);
        assert_eq!(c.stream_burst, Duration::from_secs(20));
        assert_eq!(c.fallback_rate, 2_500_000.0, "20 Mbit/s");
        assert_eq!(c.streams, 2);
        assert_eq!(c.ceiling, 20.0 * 1024.0 * 1024.0, "20 MiB/s");
        assert_eq!(c.local, LocalMode::Exempt);
        assert!(c.trusted_proxies.is_empty());
    }

    #[test]
    fn every_setting_is_read() {
        let c = with(&[
            ("TRUSTED_PROXIES", "127.0.0.1, 10.0.0.0/8,::1"),
            ("RATE_LIMIT_LOCAL", "LIMIT"),
            ("GUEST_RPS", "2.5"),
            ("GUEST_BURST", "60"),
            ("GLOBAL_RPS", "100"),
            ("GLOBAL_BURST", "500"),
            ("GUEST_STREAM_FACTOR", "1.5"),
            ("GUEST_STREAM_BURST", "1m"),
            ("GUEST_FALLBACK_RATE", "8Mbit"),
            ("GUEST_STREAMS", "3"),
            ("GUEST_BANDWIDTH_CEILING", "1Gbit/s"),
        ])
        .unwrap();
        let nets: Vec<String> = c.trusted_proxies.iter().map(ToString::to_string).collect();
        assert_eq!(nets, ["127.0.0.1/32", "10.0.0.0/8", "::1/128"]);
        assert_eq!(c.local, LocalMode::Limit);
        assert_eq!(c.guest_rps, 2.5);
        assert_eq!(c.guest_burst, 60);
        assert_eq!(c.global_rps, 100.0);
        assert_eq!(c.global_burst, 500);
        assert_eq!(c.stream_factor, 1.5);
        assert_eq!(c.stream_burst, Duration::from_secs(60));
        assert_eq!(c.fallback_rate, 1_000_000.0);
        assert_eq!(c.streams, 3);
        assert_eq!(c.ceiling, 125_000_000.0);
    }

    #[test]
    fn empty_counts_as_unset() {
        assert_eq!(with(&[("GUEST_RPS", "  ")]).unwrap().guest_rps, 10.0);
    }

    #[test]
    fn a_bad_value_names_its_variable() {
        for (var, value) in [
            ("GUEST_RPS", "0"),
            ("GUEST_RPS", "-1"),
            ("GUEST_RPS", "NaN"),
            ("GUEST_RPS", "inf"),
            ("GUEST_BURST", "1.5"),
            ("GUEST_BURST", "0"),
            ("GUEST_STREAMS", "lots"),
            ("GUEST_STREAM_BURST", "20"),
            ("GUEST_STREAM_BURST", "20 fortnights"),
            ("GUEST_STREAM_BURST", "0s"),
            ("GUEST_FALLBACK_RATE", "20"),
            ("GUEST_BANDWIDTH_CEILING", "fast"),
            ("RATE_LIMIT_LOCAL", "maybe"),
            ("TRUSTED_PROXIES", "caddy.local"),
            ("TRUSTED_PROXIES", "10.0.0.0/33"),
        ] {
            let err = with(&[(var, value)]).unwrap_err();
            assert_eq!(err.var, var, "{value}");
            assert_eq!(err.value, value);
            assert!(err.to_string().starts_with(var), "{err}");
        }
    }

    #[test]
    fn rates_take_bit_or_byte_units() {
        assert_eq!(parse_rate("8bit"), Ok(1.0));
        assert_eq!(parse_rate("8kbit"), Ok(1000.0));
        assert_eq!(parse_rate("20Mbit"), Ok(2_500_000.0));
        assert_eq!(parse_rate("20mbit/s"), Ok(2_500_000.0));
        assert_eq!(parse_rate("1Gbit"), Ok(125_000_000.0));
        assert_eq!(parse_rate("1kB"), Ok(1000.0));
        assert_eq!(parse_rate("2MB/s"), Ok(2_000_000.0));
        assert_eq!(parse_rate("1GBps"), Ok(1e9));
        assert_eq!(parse_rate("1KiB"), Ok(1024.0));
        assert_eq!(parse_rate("20 MiB/s"), Ok(20_971_520.0));
        assert_eq!(parse_rate("1GiB"), Ok(1_073_741_824.0));
        assert_eq!(parse_rate("100B"), Ok(100.0));
        assert!(parse_rate("100").is_err());
        assert!(parse_rate("100 furlongs").is_err());
        assert!(parse_rate("0Mbit").is_err());
    }
}
