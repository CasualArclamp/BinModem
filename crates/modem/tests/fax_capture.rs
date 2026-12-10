//! Answer a recorded fax call again, off-line.
//!
//! ```text
//! FAX_CAPTURE=F:/codebases/BinModem/dist/captures/live-1796895127.wav \
//!     cargo test -p modem --release --test fax_capture -- --ignored --nocapture
//! ```
//!
//! Ignored, because it needs a recording. Channel 0 of a capture is what
//! arrived. An answering fax call is fed it sample by sample, and says the
//! same things at the same times as the call that was recorded. Each frame
//! heard is printed, and each JPEG stream that arrived goes to
//! `FAX_CAPTURE_OUT` (a folder), if that is set, with the picture as a PPM.

use modem::FaxCall;

#[test]
#[ignore = "needs a recording: FAX_CAPTURE=path"]
fn answer_a_fax_capture_again() {
    let path = std::env::var("FAX_CAPTURE").expect("FAX_CAPTURE=path to a capture");
    let out = std::env::var("FAX_CAPTURE_OUT").ok();
    let wav = line::wav::read(&path).expect("could not read the recording");
    let fs = f64::from(wav.sample_rate);
    let mut call = FaxCall::answer(fs, "").with_v34(true);
    let mut phase = "";
    for (i, &s) in wav.channel(0).iter().enumerate() {
        call.step(f64::from(s));
        let now = i as f64 / fs;
        for message in call.take_heard() {
            let fif = &message.fif[..message.fif.len().min(40)];
            println!("{now:8.3}s heard {:?} {fif:02x?}", message.frame);
        }
        for exchanged in call.take_exchange() {
            if exchanged.ours {
                println!("{now:8.3}s sent  {:?}", exchanged.frame);
            }
        }
        if call.phase_name() != phase {
            phase = call.phase_name();
            println!("{now:8.3}s -- {phase}, {} lines", call.lines_received());
        }
        while let Some((sheet, picture)) = call.take_received_picture() {
            println!(
                "{now:8.3}s picture {sheet}: {} x {}, {} components, {} octets of JPEG",
                picture.width,
                picture.height,
                picture.components,
                picture.jpeg.len()
            );
            if let Some(out) = &out {
                let file = format!("{out}/sheet-{sheet}.jpg");
                std::fs::write(&file, &picture.jpeg).expect("could not write the stream");
                // And the picture as this end read it, as a PPM.
                let mut ppm = format!("P6 {} {} 255\n", picture.width, picture.height).into_bytes();
                ppm.extend_from_slice(&picture.rgb());
                std::fs::write(format!("{out}/sheet-{sheet}.ppm"), ppm).expect("could not write the picture");
            }
        }
    }
    println!("trouble: {:?}, pages: {}", call.trouble(), call.pages_received());
}
