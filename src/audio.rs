//! One 20 ms stereo Opus packet per audio message. The session owns the
//! encrypted transport and starts these workers only after explicit consent.
use crossbeam_channel::{Receiver, RecvTimeoutError};
use opus::{Application, Bitrate, Channels, Decoder, Encoder};
use std::{
    io,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

#[cfg(not(feature = "smoke"))]
use crate::sound_device::{Player, Recorder};
#[cfg(feature = "smoke")]
use std::sync::atomic::AtomicUsize;

const RATE: u32 = 48_000;
const FRAMES: usize = 960;
const SAMPLES: usize = FRAMES * 2;
const PERIOD: Duration = Duration::from_millis(20);
const MAX_PACKET: usize = 1275;
const MAX_BUFFERED: usize = 3;

#[cfg(feature = "smoke")]
pub static TEST_PACKETS: AtomicUsize = AtomicUsize::new(0);

fn encoder() -> io::Result<Encoder> {
    let mut enc =
        Encoder::new(RATE, Channels::Stereo, Application::Audio).map_err(io::Error::other)?;
    enc.set_bitrate(Bitrate::Bits(96_000))
        .map_err(io::Error::other)?;
    enc.set_complexity(5).map_err(io::Error::other)?;
    Ok(enc)
}

fn encode(enc: &mut Encoder, pcm: &[i16; SAMPLES]) -> io::Result<Vec<u8>> {
    let mut packet = [0; MAX_PACKET];
    let n = enc.encode(pcm, &mut packet).map_err(io::Error::other)?;
    Ok(packet[..n].to_vec())
}

fn decode(dec: &mut Decoder, packet: &[u8], pcm: &mut [i16; SAMPLES]) -> io::Result<()> {
    let invalid = |e| io::Error::new(io::ErrorKind::InvalidData, e);
    // An empty input asks libopus for packet-loss concealment. No such
    // messages are sent on this reliable transport.
    if !(1..=MAX_PACKET).contains(&packet.len())
        || dec.get_nb_samples(packet).map_err(invalid)? != FRAMES
        || dec.decode(packet, pcm, false).map_err(invalid)? != FRAMES
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid Opus frame",
        ));
    }
    Ok(())
}

#[cfg(any(test, feature = "smoke"))]
fn test_signal(pcm: &mut [i16; SAMPLES]) {
    // A deterministic, non-silent signal. No sound device is opened in smoke builds.
    let mut state = 17_u32;
    for sample in pcm {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        *sample = (state >> 16) as i16 / 4;
    }
}

/// The sender should enqueue without blocking. A slow video/network worker
/// must not leave the audio capture thread waiting for an acknowledgement.
pub fn record(
    stop: &AtomicBool,
    mut send: impl FnMut(Vec<u8>) -> io::Result<()>,
) -> io::Result<()> {
    if stop.load(Ordering::Acquire) {
        return Ok(());
    }
    let mut enc = encoder()?;
    let mut pcm = [0; SAMPLES];
    #[cfg(not(feature = "smoke"))]
    let mut device = Recorder::new()?;
    #[cfg(feature = "smoke")]
    test_signal(&mut pcm);
    while !stop.load(Ordering::Acquire) {
        #[cfg(not(feature = "smoke"))]
        if !device.read(&mut pcm)? {
            continue;
        }
        #[cfg(feature = "smoke")]
        std::thread::sleep(PERIOD);
        let packet = encode(&mut enc, &pcm)?;
        if !stop.load(Ordering::Acquire) {
            send(packet)?;
        }
    }
    Ok(())
}

/// After a network stall, discard old packets rather than playing a long
/// burst behind the video. Drain a snapshot so new arrivals cannot starve us.
fn catch_up(mut packet: Vec<u8>, incoming: &Receiver<Vec<u8>>) -> Vec<u8> {
    let excess = incoming.len().saturating_sub(MAX_BUFFERED - 1);
    for next in incoming.try_iter().take(excess) {
        packet = next;
    }
    packet
}

pub fn play(stop: &AtomicBool, muted: &AtomicBool, incoming: Receiver<Vec<u8>>) -> io::Result<()> {
    let mut dec = Decoder::new(RATE, Channels::Stereo).map_err(io::Error::other)?;
    let mut pcm = [0; SAMPLES];
    #[cfg(not(feature = "smoke"))]
    let mut device: Option<Player> = None;
    while !stop.load(Ordering::Acquire) {
        let packet = match incoming.recv_timeout(PERIOD) {
            Ok(data) => catch_up(data, &incoming),
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        // Keep decoder history current even while the viewer is muted.
        decode(&mut dec, &packet, &mut pcm)?;
        #[cfg(feature = "smoke")]
        TEST_PACKETS.fetch_add(1, Ordering::Release);
        if stop.load(Ordering::Acquire) {
            break;
        }
        if muted.load(Ordering::Acquire) {
            // Release buffered samples too, so unmuting starts at live audio.
            #[cfg(not(feature = "smoke"))]
            drop(device.take());
            continue;
        }
        #[cfg(not(feature = "smoke"))]
        match &mut device {
            Some(player) => player.write(&pcm)?,
            None => {
                let mut player = Player::new()?;
                if !stop.load(Ordering::Acquire) && !muted.load(Ordering::Acquire) {
                    player.write(&pcm)?;
                    device = Some(player);
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stereo_roundtrip() {
        let mut enc = encoder().unwrap();
        let mut dec = Decoder::new(RATE, Channels::Stereo).unwrap();
        let mut pcm = [0; SAMPLES];
        test_signal(&mut pcm);
        let packet = encode(&mut enc, &pcm).unwrap();
        assert!((1..=MAX_PACKET).contains(&packet.len()));
        let mut samples = [0; SAMPLES];
        decode(&mut dec, &packet, &mut samples).unwrap();
        for ch in 0..2 {
            assert!(
                samples[ch..]
                    .iter()
                    .step_by(2)
                    .any(|s| s.unsigned_abs() > 128)
            );
        }
    }

    #[test]
    fn rejects_invalid_lengths_and_other_frame_durations() {
        let mut enc = encoder().unwrap();
        let mut dec = Decoder::new(RATE, Channels::Stereo).unwrap();
        let mut out = [0; SAMPLES];
        let short = enc.encode_vec(&[0; SAMPLES / 2], MAX_PACKET).unwrap();
        let long = enc.encode_vec(&[0; SAMPLES * 2], MAX_PACKET).unwrap();
        for packet in [vec![], vec![0; MAX_PACKET + 1], vec![0xff], short, long] {
            assert_eq!(
                decode(&mut dec, &packet, &mut out).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
    }

    #[test]
    fn a_burst_keeps_only_recent_audio() {
        let (tx, rx) = crossbeam_channel::bounded(8);
        for n in 0..8 {
            tx.send(vec![n]).unwrap();
        }
        assert_eq!(catch_up(rx.recv().unwrap(), &rx), [5]);
        assert_eq!(rx.len(), 2);
        assert_eq!(catch_up(rx.recv().unwrap(), &rx), [6]);
    }

    #[test]
    fn stopped_workers_do_not_start_devices_or_send() {
        let stop = AtomicBool::new(true);
        record(&stop, |_| panic!("unexpected send")).unwrap();
        let (_tx, rx) = crossbeam_channel::bounded(1);
        play(&stop, &AtomicBool::new(false), rx).unwrap();
    }

    #[cfg(feature = "smoke")]
    #[test]
    fn smoke_transport_decodes_without_opening_devices() {
        let (tx, rx) = crossbeam_channel::bounded(1);
        let stop = AtomicBool::new(false);
        record(&stop, |packet| {
            tx.send(packet).unwrap();
            stop.store(true, Ordering::Release);
            Ok(())
        })
        .unwrap();
        drop(tx);
        let before = TEST_PACKETS.load(Ordering::Acquire);
        play(&AtomicBool::new(false), &AtomicBool::new(false), rx).unwrap();
        assert_eq!(TEST_PACKETS.load(Ordering::Acquire), before + 1);
    }
}
