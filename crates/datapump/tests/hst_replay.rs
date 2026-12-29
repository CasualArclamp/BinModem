//! The forward receiver on a recording of a real Courier.
//!
//! The recording is not in the repository. `HST_REPLAY` names a file of G.711
//! mu-law octets, 80 heard and then 80 sent, over and over, which is what
//! libv90modem's `test/fixtures/courier-hst-ans.raw.xz` holds unpacked.

use datapump::hst::ForwardRx;
use ec::hdlc::{Decoder, Fcs};

fn ulaw(octet: u8) -> f64 {
    let u = !octet;
    let size = (((i32::from(u & 0x0F) << 3) + 0x84) << (u >> 4 & 7)) - 0x84;
    f64::from(if u & 0x80 != 0 { -size } else { size }) / 32_768.0
}

#[test]
#[ignore = "needs a recording, in HST_REPLAY"]
fn a_couriers_opening_is_trained_on_and_its_frames_read() {
    let path = std::env::var("HST_REPLAY").expect("HST_REPLAY names the recording");
    let file = std::fs::read(path).expect("the recording");
    let mut rx = ForwardRx::new(8000.0);
    rx.open();
    let mut dec = Decoder::new(Fcs::Bits16);
    let (mut good, mut bad, mut was) = (0, 0, false);
    for (n, &octet) in file.chunks(160).flat_map(|block| &block[..block.len().min(80)]).enumerate() {
        rx.feed(ulaw(octet));
        let now = n as f64 / 8000.0;
        if rx.in_data() != was {
            was = rx.in_data();
            println!("{now:.3} s: data {was}, {:?}, HST's training {}, {:.1} dB", rx.rate(), rx.heard_hst(), rx.snr_db());
        }
        for bit in rx.take_bits() {
            match dec.feed(bit) {
                Some(Ok(frame)) => {
                    good += 1;
                    if good < 12 {
                        println!("{now:.3} s: {:02x?} ({} octets), {:.1} dB", &frame[..frame.len().min(6)], frame.len(), rx.snr_db());
                    }
                }
                Some(Err(_)) => {
                    bad += 1;
                    if bad < 4 {
                        println!("{now:.3} s: a bad frame, after {good} good");
                    }
                }
                None => {}
            }
        }
    }
    println!("{good} frames good, {bad} bad");
    assert!(rx.heard_hst());
    assert!(good > 0);
}
