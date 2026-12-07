use iroh::dns::{BoxIter, DnsError, Resolver, TxtRecordData};
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::pin::Pin;

const IPV6_ALIAS_SUFFIX: &str = ".herdr-net.invalid";
const LEGACY_IPV6_ALIAS_SUFFIX: &str = ".herdr-home.invalid";

#[derive(Debug, Clone, Copy)]
pub(super) struct System;

pub(super) fn format_ipv6_alias(ip: Ipv6Addr) -> String {
    format!("ip6-{:032x}{IPV6_ALIAS_SUFFIX}", ip.to_bits())
}

pub(super) fn ipv6_alias(host: &str) -> Option<Ipv6Addr> {
    let rest = host.strip_prefix("ip6-")?;
    let hex = rest.strip_suffix(IPV6_ALIAS_SUFFIX).or_else(|| rest.strip_suffix(LEGACY_IPV6_ALIAS_SUFFIX))?;
    if hex.len() != 32 {
        return None;
    }
    Some(Ipv6Addr::from_bits(u128::from_str_radix(hex, 16).ok()?))
}

type Lookup<T> = Pin<Box<dyn Future<Output = Result<BoxIter<T>, DnsError>> + Send>>;

async fn lookup(host: String) -> std::vec::IntoIter<IpAddr> {
    let alias = ipv6_alias(&host);
    let system = if alias.is_none() { tokio::net::lookup_host((host.as_str(), 0)).await.ok() } else { None };
    alias
        .map(IpAddr::from)
        .into_iter()
        .chain(system.into_iter().flatten().map(|addr| addr.ip()))
        .collect::<Vec<_>>()
        .into_iter()
}

impl Resolver for System {
    fn lookup_ipv4(&self, host: String) -> Lookup<Ipv4Addr> {
        Box::pin(async move {
            Ok(Box::new(lookup(host).await.filter_map(|ip| match ip {
                IpAddr::V4(ip) => Some(ip),
                _ => None,
            })) as BoxIter<_>)
        })
    }

    fn lookup_ipv6(&self, host: String) -> Lookup<Ipv6Addr> {
        Box::pin(async move {
            Ok(Box::new(lookup(host).await.filter_map(|ip| match ip {
                IpAddr::V6(ip) => Some(ip),
                _ => None,
            })) as BoxIter<_>)
        })
    }

    fn lookup_txt(&self, _: String) -> Lookup<TxtRecordData> {
        Box::pin(async { Ok(Box::new(std::iter::empty()) as BoxIter<_>) })
    }

    fn clear_cache(&self) {}

    fn reset(&self) -> Box<dyn Resolver> {
        Box::new(*self)
    }
}
