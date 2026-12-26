//! The key a limit per client address counts by.

use std::net::{IpAddr, Ipv6Addr};

/// The key `client` counts by where a limit is per address: an IPv4 address
/// as itself, an IPv4-mapped IPv6 address as its IPv4 address, and any other
/// IPv6 address by its /64, which an ordinary host holds whole.
#[must_use]
pub fn address_key(client: IpAddr) -> IpAddr {
    match client {
        IpAddr::V4(_) => client,
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or_else(
            || IpAddr::V6(Ipv6Addr::from_bits(v6.to_bits() & !u128::from(u64::MAX))),
            IpAddr::V4,
        ),
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::ipv4_as_itself("192.0.2.7", "192.0.2.7")]
    #[case::loopback_as_itself("127.0.0.1", "127.0.0.1")]
    #[case::ipv6_by_its_64("2001:db8:1:2:aaaa:bbbb:cccc:dddd", "2001:db8:1:2::")]
    #[case::ipv6_loopback_by_its_64("::1", "::")]
    #[case::ipv4_mapped_as_ipv4("::ffff:192.0.2.7", "192.0.2.7")]
    fn a_client_is_keyed_by_its_address_or_its_ipv6_64(
        #[case] client: IpAddr,
        #[case] key: IpAddr,
    ) {
        assert_eq!(address_key(client), key);
    }
}
