//! One access unit per message. Both H.264 backends use progressive 8-bit
//! 4:2:0 and send headers with their first IDR. No reordering queue.
use crate::nvenc::NvEncoder;
use image::{RgbImage, codecs::jpeg::JpegEncoder};
use openh264::{
    OpenH264API, Timestamp,
    decoder::Decoder as H264Decoder,
    encoder::{
        BitRate, Complexity, Encoder as H264Encoder, EncoderConfig, FrameRate, FrameType,
        IntraFramePeriod, Profile, RateControlMode, UsageType, VuiConfig,
    },
    formats::{YUVSlices, YUVSource},
};
use openh264_sys2::{
    ENCODER_OPTION_BITRATE, ENCODER_OPTION_MAX_BITRATE, SBitrateInfo, SPATIAL_LAYER_0,
    SPATIAL_LAYER_ALL, cmResultSuccess,
};
use std::{
    io,
    time::{Duration, Instant},
};
use yuv::{
    YuvChromaSubsampling, YuvConversionMode, YuvPlanarImage, YuvPlanarImageMut, YuvRange,
    YuvStandardMatrix, rgb_to_yuv420, yuv420_to_rgb,
};

// Leave room for the packet type, timestamps and other transport metadata.
const MAX_PACKET: usize = 4 * 1024 * 1024 - 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    H264,
    Jpeg,
}

fn valid_size(w: u32, h: u32) -> bool {
    w.min(h) >= 16 && w.max(h) <= 2560 && w.min(h) <= 1440 && (w | h) & 1 == 0
}

fn invalid(msg: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

struct Software {
    encoder: H264Encoder,
    // Reuse the three I420 allocations for the entire session.
    planes: YuvPlanarImageMut<'static, u8>,
    frame: u64,
    fps: u32,
    last_output: Instant,
    skipped: bool,
}

impl Software {
    fn new(w: u32, h: u32, fps: u32, bitrate: u32) -> io::Result<Self> {
        // OpenH264's rate controller accepts 1–60 fps.
        let fps = fps.min(60);
        Ok(Self {
            encoder: Self::encoder(fps, bitrate)?,
            planes: YuvPlanarImageMut::alloc(w, h, YuvChromaSubsampling::Yuv420),
            frame: 0,
            fps,
            last_output: Instant::now(),
            skipped: false,
        })
    }

    fn encoder(fps: u32, bitrate: u32) -> io::Result<H264Encoder> {
        let config = EncoderConfig::new()
            // ScreenContentRealTime forces scene detection and can emit an
            // IDR for every panning frame, starving the stream after a rate
            // drop. Keep periodic IDRs while allowing motion prediction.
            .usage_type(UsageType::CameraVideoRealTime)
            .scene_change_detect(false)
            .profile(Profile::Baseline)
            .complexity(Complexity::Low)
            .adaptive_quantization(false)
            .background_detection(false)
            .bitrate(BitRate::from_bps(bitrate))
            .rate_control_mode(RateControlMode::Bitrate)
            .max_frame_rate(FrameRate::from_hz(fps as f32))
            .skip_frames(true)
            .intra_frame_period(IntraFramePeriod::from_num_frames(fps * 2))
            .vui(VuiConfig::bt601());
        H264Encoder::with_api_config(OpenH264API::from_source(), config).map_err(io::Error::other)
    }

    fn set_bitrate(&mut self, bitrate: u32, ceiling: u32) -> io::Result<()> {
        // The wrapper does not initialize its native encoder until encode_at.
        if self.frame == 0 {
            self.encoder = Self::encoder(self.fps, bitrate)?;
            return Ok(());
        }
        // An encoder that started after a downshift (e.g. GPU fallback)
        // has a lower per-layer maximum. Allow recovery up to the profile
        // ceiling before changing the target for our single spatial layer.
        for (option, layer, bps) in [
            (ENCODER_OPTION_MAX_BITRATE, SPATIAL_LAYER_0, ceiling),
            (ENCODER_OPTION_BITRATE, SPATIAL_LAYER_ALL, bitrate),
        ] {
            let mut info = SBitrateInfo {
                iLayer: layer,
                iBitrate: bps as i32,
            };
            // SAFETY: both options consume an SBitrateInfo synchronously.
            // We own the initialized encoder between frames, change no
            // dimensions or format and never borrow the previous output.
            let status = unsafe {
                self.encoder
                    .raw_api()
                    .set_option(option, (&raw mut info).cast())
            };
            if status != cmResultSuccess {
                return Err(io::Error::other(format!("OpenH264 bitrate: {status}")));
            }
        }
        Ok(())
    }

    fn encode_at(&mut self, frame: &RgbImage, now: Instant) -> io::Result<Option<Vec<u8>>> {
        // A still PipeWire source can repeat its last picture only once
        // per second. Rate control may skip dozens of frames after a large
        // rate change. Keep video and ACKs alive before the session timeout.
        if self.skipped && now.duration_since(self.last_output) >= Duration::from_secs(3) {
            self.encoder.force_intra_frame();
        }
        let p = &mut self.planes;
        rgb_to_yuv420(
            p,
            frame.as_raw(),
            frame.width() * 3,
            YuvRange::Limited,
            YuvStandardMatrix::Bt601,
            YuvConversionMode::Balanced,
        )
        .map_err(io::Error::other)?;
        let source = YUVSlices::new(
            (p.y_plane.borrow(), p.u_plane.borrow(), p.v_plane.borrow()),
            (p.width as usize, p.height as usize),
            (
                p.y_stride as usize,
                p.u_stride as usize,
                p.v_stride as usize,
            ),
        );
        let ts = Timestamp::from_millis(self.frame * 1000 / u64::from(self.fps));
        self.frame += 1;
        let output = self
            .encoder
            .encode_at(&source, ts)
            .map_err(io::Error::other)?;
        self.skipped = output.frame_type() == FrameType::Skip;
        if !self.skipped {
            self.last_output = now;
        }
        match output.frame_type() {
            FrameType::Skip => Ok(None),
            FrameType::Invalid => Err(invalid("invalid OpenH264 frame")),
            _ => Ok(Some(output.to_vec())),
        }
    }
}

enum Backend {
    Nvidia(Box<NvEncoder>),
    Cpu(Box<Software>),
    Jpeg,
}

pub struct Encoder {
    size: (u32, u32),
    fps: u32,
    bitrate: u32,
    ceiling: u32,
    backend: Backend,
}

impl Encoder {
    #[cfg(test)]
    pub fn new(w: u32, h: u32, fps: u32, bitrate_bps: u32, prefer_nvenc: bool) -> io::Result<Self> {
        Self::with_rate(w, h, fps, bitrate_bps, bitrate_bps, prefer_nvenc)
    }

    // Initialize directly at the adapted rate after a resize. A hardware
    // driver can support encoding but reject dynamic reconfiguration.
    pub fn with_rate(
        w: u32,
        h: u32,
        fps: u32,
        bitrate_bps: u32,
        ceiling: u32,
        prefer_nvenc: bool,
    ) -> io::Result<Self> {
        if !valid_size(w, h)
            || !(1..=240).contains(&fps)
            || !(fps..=ceiling).contains(&bitrate_bps)
            || ceiling > i32::MAX as u32
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid encoder configuration",
            ));
        }
        let mut this = Self {
            size: (w, h),
            fps,
            bitrate: bitrate_bps,
            ceiling,
            backend: Backend::Jpeg,
        };
        if prefer_nvenc && let Ok(nv) = NvEncoder::new(w, h, fps, bitrate_bps) {
            this.backend = Backend::Nvidia(Box::new(nv));
        } else {
            this.start_software();
        }
        Ok(this)
    }

    /// Change the rate between pictures. Keep the current encoder and target
    /// if a driver rejects dynamic reconfiguration. A later encode failure
    /// still goes through the normal fallback path at the last accepted rate.
    pub fn set_bitrate(&mut self, bitrate_bps: u32) -> io::Result<()> {
        // Rate control needs at least one bit per frame.
        if !(self.fps..=self.ceiling).contains(&bitrate_bps) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        if bitrate_bps == self.bitrate {
            return Ok(());
        }
        match &mut self.backend {
            Backend::Nvidia(nv) => nv.set_bitrate(bitrate_bps)?,
            Backend::Cpu(cpu) => cpu.set_bitrate(bitrate_bps, self.ceiling)?,
            Backend::Jpeg => {}
        }
        self.bitrate = bitrate_bps;
        Ok(())
    }

    fn start_software(&mut self) {
        self.backend = match Software::new(self.size.0, self.size.1, self.fps, self.bitrate) {
            Ok(cpu) => Backend::Cpu(Box::new(cpu)),
            Err(e) => {
                eprintln!("OpenH264 unavailable, switching to JPEG: {e}");
                Backend::Jpeg
            }
        };
    }

    pub fn codec(&self) -> Codec {
        match self.backend {
            Backend::Nvidia(_) | Backend::Cpu(_) => Codec::H264,
            Backend::Jpeg => Codec::Jpeg,
        }
    }

    pub fn name(&self) -> &'static str {
        match self.backend {
            Backend::Nvidia(_) => "NVENC",
            Backend::Cpu(_) => "OpenH264",
            Backend::Jpeg => "JPEG",
        }
    }

    /// Check codec() and name() *after* encoding. On a device failure this
    /// retries the very same frame using a fresh encoder and its own headers.
    pub fn encode(&mut self, frame: &RgbImage) -> io::Result<Option<Vec<u8>>> {
        if frame.dimensions() != self.size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "encoder size changed",
            ));
        }
        loop {
            let encoded = match &mut self.backend {
                Backend::Nvidia(nv) => nv.encode(frame).map(Some),
                Backend::Cpu(cpu) => cpu.encode_at(frame, Instant::now()),
                Backend::Jpeg => {
                    let mut data = Vec::new();
                    // JPEG has no bitrate controller. Map the fraction of
                    // the target to a bounded 32–78 quality range.
                    let quality =
                        32 + (46 * u64::from(self.bitrate) / u64::from(self.ceiling)) as u8;
                    JpegEncoder::new_with_quality(&mut data, quality)
                        .encode_image(frame)
                        .map_err(io::Error::other)?;
                    Ok(Some(data))
                }
            };
            let error = match encoded {
                Ok(None) => return Ok(None),
                Ok(Some(bytes)) if (1..=MAX_PACKET).contains(&bytes.len()) => {
                    return Ok(Some(bytes));
                }
                Ok(_) => invalid("invalid encoded size"),
                Err(e) => e,
            };
            match self.backend {
                Backend::Nvidia(_) => {
                    eprintln!("NVENC failed, switching to software: {error}");
                    self.start_software();
                }
                Backend::Cpu(_) => {
                    eprintln!("OpenH264 failed, switching to JPEG: {error}");
                    self.backend = Backend::Jpeg;
                }
                Backend::Jpeg => return Err(error),
            }
        }
    }
}

type Frame = slint::SharedPixelBuffer<slint::Rgb8Pixel>;

pub struct Decoder {
    h264: Option<H264Decoder>,
    spare: Option<Frame>,
}

impl Decoder {
    pub fn new() -> Self {
        Self {
            h264: None,
            spare: None,
        }
    }

    // Recycle a buffer only after the viewer has replaced it. Slint's
    // copy-on-write protects frames still held by the renderer.
    pub fn recycle(&mut self, frame: Option<Frame>) {
        self.spare = frame;
    }

    pub fn decode(&mut self, codec: Codec, data: &[u8]) -> io::Result<Option<Frame>> {
        if !(1..=MAX_PACKET).contains(&data.len()) {
            return Err(invalid("invalid video packet size"));
        }
        if codec == Codec::Jpeg {
            self.h264 = None;
            let image = crate::capture::decode(data)?;
            if !valid_size(image.width(), image.height()) {
                return Err(invalid("unexpected JPEG dimensions"));
            }
            return Ok(Some(Frame::clone_from_slice(
                image.as_raw(),
                image.width(),
                image.height(),
            )));
        }
        validate_annex_b(data, self.h264.is_none())?;
        let decoder = match self.h264.as_mut() {
            Some(existing) => existing,
            None => self
                .h264
                .insert(H264Decoder::new().map_err(io::Error::other)?),
        };
        let Some(decoded) = decoder
            .decode(data)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?
        else {
            return Ok(None);
        };
        let (w, h) = decoded.dimensions_i32();
        let (width, height) = (w as u32, h as u32);
        if !valid_size(width, height) {
            return Err(invalid("unexpected H.264 dimensions"));
        }
        let (y, u, v) = decoded.strides();
        let planes = YuvPlanarImage {
            width,
            height,
            y_plane: decoded.y(),
            y_stride: y as u32,
            u_plane: decoded.u(),
            u_stride: u as u32,
            v_plane: decoded.v(),
            v_stride: v as u32,
        };
        let mut image = self
            .spare
            .take()
            .filter(|f| f.width() == width && f.height() == height)
            .unwrap_or_else(|| Frame::new(width, height));
        yuv420_to_rgb(
            &planes,
            image.make_mut_bytes(),
            width * 3,
            YuvRange::Limited,
            YuvStandardMatrix::Bt601,
        )
        .map_err(io::Error::other)?;
        Ok(Some(image))
    }
}

// Restrict incoming Annex B to the subset emitted by Remora. Inspect parameter
// sets *before* OpenH264 allocates reference pictures, including mid-stream SPS
// changes. The native decoder is still responsible for parsing the actual image.
fn validate_annex_b(data: &[u8], first: bool) -> io::Result<()> {
    if !data.starts_with(&[0, 0, 1]) && !data.starts_with(&[0, 0, 0, 1]) {
        return Err(invalid("missing Annex B prefix"));
    }
    let (mut sps, mut pps, mut picture) = (false, false, false);
    for (count, nal) in openh264::nal_units(data).enumerate() {
        // nal_units normalizes the start prefix to 00 00 01.
        if count >= 128 || nal.len() < 5 || nal[3] & 0x80 != 0 {
            return Err(invalid("malformed H.264 NAL"));
        }
        let body = &nal[4..];
        match nal[3] & 31 {
            7 if !picture && !sps && body.len() <= 1024 => {
                validate_sps(body)?;
                sps = true;
            }
            8 if !picture && !pps && body.len() <= 1024 => {
                let mut bits = Bits::new(body);
                if bits.ue()? > 255 || bits.ue()? > 31 {
                    return Err(invalid("invalid picture parameter set ID"));
                }
                pps = true;
            }
            1 | 5 => {
                if first && (!sps || !pps || nal[3] & 31 != 5) {
                    return Err(invalid("first access unit must include SPS, PPS and IDR"));
                }
                let mut bits = Bits::new(&body[..body.len().min(16)]);
                // Multiple slices can describe one picture, but each message
                // must start exactly one new picture and contain its first slice.
                let first_mb = bits.ue()?;
                if (first_mb == 0) == picture || first_mb >= (2560 / 16) * (1440 / 16) {
                    return Err(invalid("invalid slice boundary"));
                }
                let kind = bits.ue()?;
                if !matches!(kind, 0 | 2 | 5 | 7) || (nal[3] & 31 == 5 && kind % 5 != 2) {
                    return Err(invalid("expected I/P slice"));
                }
                if bits.ue()? > 255 {
                    return Err(invalid("invalid slice parameter set ID"));
                }
                picture = true;
            }
            6 | 9 | 12 => {} // SEI, access unit delimiter, filler
            _ => return Err(invalid("unsupported H.264 NAL")),
        }
    }
    if !picture {
        return Err(invalid("missing H.264 picture"));
    }
    Ok(())
}

fn validate_sps(body: &[u8]) -> io::Result<()> {
    let mut bits = Bits::new(body);
    let profile = bits.take(8)?;
    bits.take(16)?; // constraints, level
    if bits.ue()? > 31 {
        return Err(invalid("invalid parameter set ID"));
    }
    match profile {
        66 | 77 | 88 => {} // baseline, main, extended
        100 => {
            if bits.ue()? != 1 || bits.ue()? != 0 || bits.ue()? != 0 || bits.take(2)? != 0 {
                return Err(invalid("expected 8-bit 4:2:0 without scaling lists"));
            }
        }
        _ => return Err(invalid("unsupported H.264 profile")),
    }
    if bits.ue()? > 12 {
        // log2_max_frame_num_minus4
        return Err(invalid("invalid frame number width"));
    }
    match bits.ue()? {
        0 => {
            if bits.ue()? > 12 {
                // log2_max_pic_order_cnt_lsb_minus4
                return Err(invalid("invalid picture order width"));
            }
        }
        1 => {
            bits.take(1)?;
            bits.ue()?;
            bits.ue()?;
            let cycle = bits.ue()?;
            if cycle > 255 {
                return Err(invalid("invalid picture order cycle"));
            }
            for _ in 0..cycle {
                bits.ue()?;
            }
        }
        2 => {}
        _ => return Err(invalid("invalid picture order type")),
    }
    if bits.ue()? > 8 {
        return Err(invalid("too many reference frames"));
    }
    bits.take(1)?; // gaps_in_frame_num_value_allowed_flag
    let w = bits.ue()?;
    let h = bits.ue()?;
    if w.max(h) >= 2560 / 16 || w.min(h) >= 1440 / 16 || bits.take(1)? != 1 {
        return Err(invalid("expected progressive video up to 2560x1440"));
    }
    Ok(())
}

// The short prefix of a slice and the SPS are RBSP with emulation prevention
// bytes. Values read here are bounded metadata, never counts for allocation.
struct Bits<'a> {
    bytes: std::slice::Iter<'a, u8>,
    zeros: u8,
    byte: u8,
    left: u8,
}

impl<'a> Bits<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            bytes: data.iter(),
            zeros: 0,
            byte: 0,
            left: 0,
        }
    }

    fn take(&mut self, n: u32) -> io::Result<u32> {
        let mut out = 0;
        for _ in 0..n {
            if self.left == 0 {
                let mut byte = *self
                    .bytes
                    .next()
                    .ok_or_else(|| invalid("truncated H.264 header"))?;
                if self.zeros == 2 && byte == 3 {
                    byte = *self
                        .bytes
                        .next()
                        .ok_or_else(|| invalid("truncated escape"))?;
                    if byte > 3 {
                        return Err(invalid("invalid emulation prevention byte"));
                    }
                    self.zeros = 0;
                }
                self.zeros = if byte == 0 {
                    (self.zeros + 1).min(2)
                } else {
                    0
                };
                self.byte = byte;
                self.left = 8;
            }
            self.left -= 1;
            out = (out << 1) | u32::from((self.byte >> self.left) & 1);
        }
        Ok(out)
    }

    fn ue(&mut self) -> io::Result<u32> {
        let mut zeros = 0;
        while self.take(1)? == 0 {
            zeros += 1;
            if zeros > 30 {
                return Err(invalid("invalid Exp-Golomb value"));
            }
        }
        Ok(((1 << zeros) - 1) + self.take(zeros)?)
    }
}

#[cfg(test)]
mod bench;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::Scene;
    use image::Rgb;

    fn changing_rate(nvidia: bool) {
        const HIGH: u32 = 4_000_000;
        const LOW: u32 = 600_000;
        const FRAMES: u32 = 36;
        let name = if nvidia { "NVENC" } else { "OpenH264" };
        let scene = Scene::new(640, 360);
        // Start below the profile ceiling as after a resolution change.
        let mut tx = Encoder::new(640, 360, 60, 6_000_000, nvidia).unwrap();
        let mut rx = Decoder::new();
        let mut bytes = [0; 3];
        let mut decoded = [0; 3];
        let mut keyframes = Vec::new();
        // All three intervals fit inside the initial 120-frame GOP.
        for (i, bps) in [HIGH, LOW, HIGH].into_iter().enumerate() {
            for n in 0..FRAMES {
                let index = i as u32 * FRAMES + n;
                tx.set_bitrate(bps).unwrap();
                let frame = tx.encode(&scene.at(index)).unwrap();
                assert_eq!(tx.name(), name);
                let Some(packet) = frame else { continue };
                let image = rx.decode(tx.codec(), &packet).unwrap().unwrap();
                assert_eq!((image.width(), image.height()), (640, 360));
                rx.recycle(Some(image));
                if openh264::nal_units(&packet).any(|nal| nal[3] & 31 == 5) {
                    keyframes.push(index);
                }
                bytes[i] += packet.len();
                decoded[i] += 1;
            }
        }
        println!("{name}: bytes={bytes:?} decoded={decoded:?} IDR={keyframes:?}");
        assert_eq!(keyframes, [0]);
        if nvidia {
            assert_eq!(decoded, [FRAMES; 3]);
        } else {
            // OpenH264 may skip to respect the limit. Check it keeps
            // emitting pictures and promptly recovers its cadence.
            assert!(decoded[1] >= FRAMES / 4);
            assert!(decoded[0].min(decoded[2]) >= FRAMES * 3 / 4);
        }
        assert!(bytes[1] * 4 < bytes[0].min(bytes[2]) * 3);
    }

    #[test]
    fn software_lowers_and_restores_rate_in_one_gop() {
        changing_rate(false);
    }

    #[test]
    #[ignore = "requires an NVIDIA driver and supported GPU"]
    fn nvenc_lowers_and_restores_rate_in_one_gop() {
        changing_rate(true);
    }

    #[test]
    fn software_can_start_at_a_lower_rate_and_reject_invalid_updates() {
        assert!(Encoder::with_rate(320, 180, 30, 500_000, 499_999, false).is_err());
        let mut tx = Encoder::with_rate(320, 180, 30, 500_000, 2_000_000, false).unwrap();
        let scene = Scene::new(320, 180);
        let mut rx = Decoder::new();
        let first = tx.encode(&scene.at(0)).unwrap().unwrap();
        assert!(rx.decode(tx.codec(), &first).unwrap().is_some());
        for rate in [0, 1, 2_000_001, u32::MAX] {
            assert_eq!(
                tx.set_bitrate(rate).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
            assert_eq!(tx.bitrate, 500_000);
        }
        tx.set_bitrate(2_000_000).unwrap();
        let next = tx.encode(&scene.at(1)).unwrap().unwrap();
        assert_eq!(tx.name(), "OpenH264");
        assert!(rx.decode(tx.codec(), &next).unwrap().is_some());
    }

    #[test]
    fn slow_still_source_keeps_producing_decodable_pictures_after_a_rate_cut() {
        let scene = Scene::new(2560, 1440);
        let still = scene.at(0);
        let mut tx = Software::new(2560, 1440, 60, 18_000_000).unwrap();
        let mut rx = Decoder::new();
        let start = Instant::now();
        let first = tx.encode_at(&scene.at(5), start).unwrap().unwrap();
        assert!(rx.decode(Codec::H264, &first).unwrap().is_some());
        tx.set_bitrate(2_120_000, 18_000_000).unwrap();
        let mut previous = 0;
        for second in 1..=12 {
            let now = start + Duration::from_secs(second);
            if let Some(packet) = tx.encode_at(&still, now).unwrap() {
                let picture = rx.decode(Codec::H264, &packet).unwrap().unwrap();
                rx.recycle(Some(picture));
                previous = second;
            }
            assert!(second - previous < 3, "video stalled at {second} seconds");
        }
    }

    #[test]
    fn new_encoder_idr_resizes_an_existing_decoder() {
        let mut rx = Decoder::new();
        for (w, h) in [(640, 360), (320, 180), (360, 640), (640, 360)] {
            let mut tx = Encoder::new(w, h, 60, 10_000_000, false).unwrap();
            tx.set_bitrate(600_000).unwrap();
            let packet = tx.encode(&Scene::new(w, h).at(0)).unwrap().unwrap();
            assert_eq!(tx.name(), "OpenH264");
            validate_annex_b(&packet, true).unwrap();
            let frame = rx.decode(tx.codec(), &packet).unwrap().unwrap();
            assert_eq!((frame.width(), frame.height()), (w, h));
            rx.recycle(Some(frame));
        }
    }

    #[test]
    fn software_round_trip_uses_h264_and_handles_padded_strides() {
        let mut tx = Encoder::new(320, 180, 30, 1_000_000, false).unwrap();
        let mut rx = Decoder::new();
        let mut screen = RgbImage::from_pixel(320, 180, Rgb([139, 92, 246]));
        let mut count = 0;
        for i in 0..4 {
            for y in 0..80 {
                for x in 0..100 {
                    screen.put_pixel(x, y, Rgb([i * 60, 10, 20]));
                }
            }
            let data = tx.encode(&screen).unwrap();
            assert_eq!(tx.name(), "OpenH264");
            assert_eq!(tx.codec(), Codec::H264);
            if let Some(data) = data {
                let image = rx.decode(tx.codec(), &data).unwrap().unwrap();
                assert_eq!((image.width(), image.height()), screen.dimensions());
                let offset = (100 * image.width() as usize + 200) * 3;
                for (a, b) in image.as_bytes()[offset..offset + 3]
                    .iter()
                    .copied()
                    .zip(screen.get_pixel(200, 100).0)
                {
                    assert!(a.abs_diff(b) < 12, "color conversion {a} versus {b}");
                }
                rx.recycle(Some(image));
                count += 1;
            }
        }
        assert!(count >= 2);
    }

    #[test]
    fn jpeg_fallback_round_trip() {
        let mut tx = Encoder::new(320, 180, 60, 1_000_000, false).unwrap();
        tx.backend = Backend::Jpeg;
        let frame = Scene::new(320, 180).at(0);
        let data = tx.encode(&frame).unwrap().unwrap();
        assert_eq!(tx.codec(), Codec::Jpeg);
        let image = Decoder::new().decode(tx.codec(), &data).unwrap().unwrap();
        assert_eq!((image.width(), image.height()), (320, 180));
        tx.set_bitrate(100_000).unwrap();
        assert!(tx.encode(&frame).unwrap().unwrap().len() < data.len());
        tx.set_bitrate(1_000_000).unwrap();
        assert_eq!(tx.encode(&frame).unwrap().unwrap(), data);
    }

    #[test]
    fn rejects_invalid_configuration_and_dimension_changes() {
        for size in [(0, 180), (321, 180), (320, 181), (2562, 1440), (2560, 1442)] {
            assert!(Encoder::new(size.0, size.1, 30, 1_000_000, false).is_err());
        }
        let mut tx = Encoder::new(320, 180, 60, 1_000_000, false).unwrap();
        assert!(tx.encode(&RgbImage::new(322, 180)).is_err());
        assert_eq!(tx.name(), "OpenH264");
    }

    #[test]
    fn rejects_oversized_packets_invalid_sps_and_reordered_slices() {
        let mut rx = Decoder::new();
        for bytes in [
            &[][..],
            &[0, 0, 1],
            &[0, 0, 1, 0x67, 66],
            &[0, 0, 1, 0x65, 0xB0],
        ] {
            assert!(rx.decode(Codec::H264, bytes).is_err());
        }
        assert!(rx.decode(Codec::H264, &vec![0; MAX_PACKET + 1]).is_err());
        // first_mb_in_slice=0, slice_type=1 (B)
        assert!(validate_annex_b(&[0, 0, 1, 0x41, 0xA0], false).is_err());
        assert!(Bits::new(&[0; 8]).ue().is_err());
        assert!(rx.h264.is_none());
    }

    #[test]
    fn requires_exactly_one_picture_start_per_access_unit() {
        // P slice beginning at macroblock zero followed by another slice at one.
        let mut unit = vec![0, 0, 1, 0x41, 0xe0, 0, 0, 1, 0x41, 0x58];
        assert!(validate_annex_b(&unit, false).is_ok());
        assert!(validate_annex_b(&unit[5..], false).is_err());
        unit[9] = 0xe0;
        assert!(validate_annex_b(&unit, false).is_err());
        assert!(validate_annex_b(&[0, 0, 1, 0x65, 0xe0], false).is_err());
        assert!(Bits::new(&[0, 0, 3, 4]).take(24).is_err());
    }

    #[test]
    fn limits_sps_dimensions_before_decoding_even_after_stream_start() {
        // Baseline SPS: 160x90 macroblocks, then 161x90 (one column too large).
        let mut sps = [66, 0, 51, 0xf4, 0x01, 0x40, 0x05, 0xac, 0x80];
        assert!(validate_sps(&sps).is_ok());
        sps[5] = 0x42;
        assert!(validate_sps(&sps).is_err());
        let mut update = vec![0, 0, 0, 1, 0x67];
        update.extend(sps);
        update.extend([0, 0, 1, 0x41, 0xc0]);
        assert!(validate_annex_b(&update, false).is_err());
    }
}
