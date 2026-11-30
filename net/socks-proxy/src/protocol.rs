use std::net::{Ipv4Addr, SocketAddrV4};

#[derive(Debug, PartialEq, Eq)]
pub enum Target {
    Address(SocketAddrV4),
    Domain { name: String, port: u16 },
}

pub fn greeting(input: &[u8]) -> Option<(bool, usize)> {
    if input.len() < 2 {
        return None;
    }
    if input[0] != 5 {
        return Some((false, 2));
    }
    let end = 2 + input[1] as usize;
    let methods = input.get(2..end)?;
    Some((methods.contains(&0), end))
}

pub fn request(input: &[u8]) -> Result<Option<(Target, usize)>, u8> {
    if input.len() < 4 {
        return Ok(None);
    }
    if input[0] != 5 || input[2] != 0 {
        return Err(1);
    }
    if input[1] != 1 {
        return Err(7);
    }
    match input[3] {
        1 => {
            let Some(address) = input.get(4..10) else {
                return Ok(None);
            };
            let ip = Ipv4Addr::new(address[0], address[1], address[2], address[3]);
            let port = u16::from_be_bytes([address[4], address[5]]);
            Ok(Some((Target::Address(SocketAddrV4::new(ip, port)), 10)))
        }
        3 => domain_request(input),
        _ => Err(8),
    }
}

fn domain_request(input: &[u8]) -> Result<Option<(Target, usize)>, u8> {
    let Some(&length) = input.get(4) else {
        return Ok(None);
    };
    let end = 5 + length as usize;
    let Some(tail) = input.get(5..end + 2) else {
        return Ok(None);
    };
    let name = std::str::from_utf8(&tail[..length as usize]).map_err(|_| 4u8)?;
    if name.is_empty() || !name.is_ascii() {
        return Err(4);
    }
    let port = u16::from_be_bytes([input[end], input[end + 1]]);
    Ok(Some((
        Target::Domain {
            name: name.into(),
            port,
        },
        end + 2,
    )))
}

pub fn reply(code: u8, bound: SocketAddrV4) -> [u8; 10] {
    let ip = bound.ip().octets();
    let port = bound.port().to_be_bytes();
    [5, code, 0, 1, ip[0], ip[1], ip[2], ip[3], port[0], port[1]]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_fragmented_greeting() {
        assert_eq!(greeting(&[5]), None);
        assert_eq!(greeting(&[5, 2, 1]), None);
        assert_eq!(greeting(&[5, 2, 1, 0, 99]), Some((true, 4)));
        assert_eq!(greeting(&[5, 1, 2]), Some((false, 3)));
        assert_eq!(greeting(&[5, 0]), Some((false, 2)));
    }

    #[test]
    fn parses_domain_and_preserves_port() {
        let packet = b"\x05\x01\x00\x03\x04test\x01\xbbextra";
        for end in 0..11 {
            assert_eq!(request(&packet[..end]), Ok(None));
        }
        assert_eq!(
            request(packet),
            Ok(Some((
                Target::Domain {
                    name: "test".into(),
                    port: 443
                },
                11
            )))
        );
    }

    #[test]
    fn parses_ipv4_with_trailing_payload() {
        assert_eq!(
            request(b"\x05\x01\x00\x01\x7f\x00\x00\x01\x00\x50payload"),
            Ok(Some((
                Target::Address(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 80)),
                10
            )))
        );
    }

    #[test]
    fn rejects_bad_requests() {
        for (packet, code) in [
            (&b"\x05\x02\x00\x01"[..], 7),
            (&b"\x05\x01\x00\x04"[..], 8),
            (&b"\x05\x01\x01\x01"[..], 1),
            (&b"\x05\x01\x00\x03\x01\xff\x00\x50"[..], 4),
        ] {
            assert_eq!(request(packet), Err(code));
        }
    }
}
