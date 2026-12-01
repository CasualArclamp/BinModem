//! K56flex, the server ([`server`]) and the client ([`client`]): 32000 to
//! 56000 bit/s downstream in G.711 octets, V.34 upstream. Experimental, and
//! off unless asked for.
//!
//! K56flex is the PCM scheme Rockwell and Lucent shipped in 1997, before
//! V.90. The server is on the digital network and picks the octets the
//! network carries to the client's codec. V.8 bis selects it with a
//! non-standard block (CRe, CRd, CL, MS, ACK), V.8 and V.34's phase 2
//! follow, INFO1a's frequency offset field says K56flex, and then the
//! server sends a training of its own and its PCM data while the client
//! sends V.34 upstream.
//!
//! No standard describes it. What is here is written from facts others
//! established, each cited where it is used: libv90modem's
//! `docs/history/k56-facts.md` (github.com/georgica/libv90modem), which
//! gathers D-Modem's study of Motorola's SM56 client, the ITU's V.8 bis and
//! V.34, and a recording of a real K56flex call Gough Lui published.
//! D-Modem's tables are carried as data in `tables.rs`. No code of any of
//! them is used.
//!
//! The server is tested against simulated clients and D-Modem's only: no
//! Rockwell or Lucent modem has connected to it yet. The client has
//! connected to Netstalgia Online's server (`docs/design/k56flex.md`).

pub mod client;
pub mod encoder;
pub mod ns;
pub mod server;
mod tables;
pub mod train;

use crate::v90::ucode::{self, Law};

/// A downstream PCM symbol: bits 0 to 6 the magnitude index (0 the
/// smallest level, 127 the largest), bit 7 set when positive.
pub type Code = u8;

/// The code's value in 14-bit mu-law units ("Conventions":
/// `((2 (m & 15) + 33) << (m >> 4)) - 33`, so `0x4f` is 975).
pub fn value(code: Code) -> i32 {
    let m = i32::from(code & 0x7f);
    let v = ((2 * (m & 15) + 33) << (m >> 4)) - 33;
    if code & 0x80 != 0 { v } else { -v }
}

/// The code as a mu-law octet on the line: `0xff - m` positive, `0x7f - m`
/// negative ("Conventions"). K56flex here is mu-law only.
pub fn octet(code: Code) -> u8 {
    let m = code & 0x7f;
    if code & 0x80 != 0 { 0xff - m } else { 0x7f - m }
}

/// The octet's level, as the network's samples are given: a codeword's
/// value over 32768.
pub fn level(code: Code) -> f64 {
    let (u, negative) = ucode::from_octet(Law::Mu, octet(code));
    f64::from(ucode::amplitude(Law::Mu, u, negative)) / 32768.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_mu_law_octets_and_values() {
        assert_eq!(value(0xcf), 975);
        assert_eq!(value(0x4f), -975);
        assert_eq!(value(0x80), 0);
        assert_eq!(octet(0x80), 0xff);
        assert_eq!(octet(0x00), 0x7f);
        // The level follows the value: mu-law's 14 bits, scaled by 4.
        for code in [0x81u8, 0xcf, 0xff, 0x30] {
            let expect = f64::from(value(code)) * 4.0 / 32768.0;
            assert!((level(code) - expect).abs() < 1e-9, "{code:02x}: {} {}", level(code), expect);
        }
    }
}
