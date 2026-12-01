//! K56flex in V.8 bis: the server's CL, and the test of the client's MS.
//!
//! libv90modem's `docs/history/k56-facts.md`, "V.8bis messages", "NS block",
//! "MS test" and "Versions". The answering server opens with CRe; the
//! client answers with CRd; the server sends its CL, with K56flex's block
//! in the non-standard field; the client selects K56flex with an MS that
//! carries a block of its own; the server sends ACK(1), then ANSam, and V.8
//! follows (V.8 bis 9.9.1), where the JM selects V.34.

use v8::bis::{Kind, Message};

/// The T.35 country code of the block: the United States.
pub const COUNTRY: u8 = 0xb5;
/// The provider code: `94` is "K56flex" (the Telenetics manual's `AT&V`).
pub const PROVIDER: [u8; 2] = [0x00, 0x94];

/// The CL a real server sent in Gough Lui's recording, with the version
/// octet `0x43` (versions 1 and 2) of the facts' Ruling V1 in place of its
/// `0x42`: identification `c9 80` (V.8, ACK(1) asked for, a non-standard
/// field), the S field `80 81 c2` (data, with V.42), and the 9-octet block
/// `09 b5 02 00 94 81 83 43 46 e0`. Octet 0, the type and revision, is the
/// message's kind.
const CL: [u8; 16] = [0x12, 0xc9, 0x80, 0x80, 0x81, 0xc2, 0x09, 0xb5, 0x02, 0x00, 0x94, 0x81, 0x83, 0x43, 0x46, 0xe0];

/// The 7-octet form: no S field data, and D-Modem's server's block `07 b5
/// 02 00 94 81 83 61`, which SM56 took (the facts' decision 3, its
/// compile-time alternative, and libv90modem's `V8B_NS7`). Its version
/// octet `0x61` offers version 1 alone, so a client answers it with
/// version 1.
const CL_SHORT: [u8; 13] = [0x12, 0xc9, 0x80, 0x80, 0x80, 0x07, 0xb5, 0x02, 0x00, 0x94, 0x81, 0x83, 0x61];

/// The MS of the real client in Gough Lui's recording (a Rockwell
/// RCV56DPF): its S field echoes the CL's, and its block selects version 2
/// (`02`). SM56's MS selects version 1 alone, which a server under the
/// facts' Ruling V1 refuses, as Netstalgia's did on 2026-12-01.
const CLIENT_MS: [u8; 16] = [0x11, 0xc9, 0x80, 0x80, 0x81, 0xc2, 0x09, 0xb5, 0x02, 0x00, 0x94, 0x81, 0x81, 0x02, 0x47, 0x85];

/// The MS a K56flex client answers a server's CL with.
pub fn client_ms() -> Message {
    Message::decode(&CLIENT_MS).expect("the recorded MS parses")
}

/// The server's CL, which offers K56flex: the real server's, or with
/// `short` the 7-octet form. A client whose parser skips four level-1
/// blocks to the non-standard field, as D-Modem's does, finds the block
/// only in the short one.
pub fn capabilities(short: bool) -> Message {
    if short {
        Message::decode(&CL_SHORT).expect("the short CL parses")
    } else {
        Message::decode(&CL).expect("the recorded CL parses")
    }
}

/// Whether `message` carries a K56flex block: whether this station offers
/// K56flex, or the far end selects it.
pub fn block(message: &Message) -> Option<&[u8]> {
    // The non-standard field is blocks of a length octet and that many
    // octets (V.8 bis 8.5). A K56flex one is longer than six, has the
    // United States' code, a provider code of two octets, and bit 0 of its
    // capabilities octet set (the facts' "MS test", conditions 3 to 5).
    if !message.identify().non_standard {
        return None;
    }
    let field = &message.non_standard;
    let mut at = 0;
    while let Some(&length) = field.get(at) {
        let length = usize::from(length);
        let Some(body) = field.get(at..at + 1 + length) else { break };
        if length > 6 && body[1] == COUNTRY && body[2] == 0x02 && body[6] & 1 == 1 {
            return Some(body);
        }
        at += 1 + length;
    }
    None
}

/// What this server makes of an MS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Not K56flex's: V.8 bis judges it as it judges any other.
    NotK56,
    /// K56flex, version 2 or a version this end does not tell apart: ACK(1).
    Accept,
    /// K56flex version 1 alone: NAK(3), and V.8 follows as for no MS (the
    /// facts' Ruling V1).
    Version1,
}

/// The facts' "MS test": an MS (octet 0's low four bits 1) whose block
/// passes [`block`]. Its version octet (`o[7]`, the block's eighth) decides
/// between ACK(1) and NAK(3) only: a client that selects version 1 alone,
/// `o[7] & 0x1f` whose highest bit is bit 0, is refused, as the early WebTV
/// Plus was by the facts' "Versions".
pub fn judge(ms: &Message) -> Verdict {
    if ms.kind != Kind::Ms {
        return Verdict::NotK56;
    }
    match block(ms) {
        None => Verdict::NotK56,
        Some(body) => match body.get(7).map(|v| v & 0x1f) {
            Some(1) => Verdict::Version1,
            _ => Verdict::Accept,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(octets: &[u8]) -> Message {
        Message::decode(octets).expect("parses")
    }

    #[test]
    fn our_cl_goes_out_as_recorded() {
        assert_eq!(capabilities(false).encode(), CL.to_vec());
        assert!(block(&capabilities(false)).is_some());
        assert_eq!(capabilities(true).encode(), CL_SHORT.to_vec());
        assert!(block(&capabilities(true)).is_some());
    }

    /// The real client's MS passes (the facts' "MS test"). SM56's, echoing
    /// D-Modem's `0x61` as `0x21`, is a K56flex MS that selects version 1
    /// alone, which Ruling V1 refuses.
    #[test]
    fn the_known_clients_ms_pass() {
        let sm56 = parse(&[0x11, 0xc9, 0x80, 0x80, 0x80, 0x07, 0xb5, 0x02, 0x00, 0x94, 0x81, 0x83, 0x21]);
        let real = parse(&[0x11, 0xc9, 0x80, 0x80, 0x81, 0xc2, 0x09, 0xb5, 0x02, 0x00, 0x94, 0x81, 0x81, 0x02, 0x47, 0x85]);
        assert_eq!(judge(&sm56), Verdict::Version1);
        assert_eq!(judge(&real), Verdict::Accept);
        // SM56 echoing our 0x43: 0x03, version 2.
        let echo = parse(&[0x11, 0xc9, 0x80, 0x80, 0x80, 0x07, 0xb5, 0x02, 0x00, 0x94, 0x81, 0x83, 0x03]);
        assert_eq!(judge(&echo), Verdict::Accept);
    }

    #[test]
    fn our_client_ms_goes_out_as_recorded_and_is_accepted() {
        assert_eq!(client_ms().encode(), CLIENT_MS.to_vec());
        assert_eq!(judge(&client_ms()), Verdict::Accept);
    }

    #[test]
    fn version_1_alone_and_no_k56flex_are_told_apart() {
        let v1 = parse(&[0x11, 0xc9, 0x80, 0x80, 0x80, 0x07, 0xb5, 0x02, 0x00, 0x94, 0x81, 0x81, 0x01]);
        assert_eq!(judge(&v1), Verdict::Version1);
        // Bit 0 of the capabilities clear: not K56flex.
        let none = parse(&[0x11, 0xc9, 0x80, 0x80, 0x80, 0x07, 0xb5, 0x02, 0x00, 0x94, 0x81, 0x82, 0x02]);
        assert_eq!(judge(&none), Verdict::NotK56);
        // A block cut short.
        let short = parse(&[0x11, 0xc9, 0x80, 0x80, 0x80, 0x09, 0xb5, 0x02, 0x00, 0x94, 0x81, 0x83]);
        assert_eq!(judge(&short), Verdict::NotK56);
    }
}
