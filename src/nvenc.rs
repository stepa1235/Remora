//! Synchronous NVIDIA H.264 encoder. Driver libraries are opened only on the
//! capture worker. The CUDA context, encoder and buffers never leave that thread.
//! We use the SDK crate's generated ABI only, so PCs without NVIDIA can start.
use image::RgbImage;
use libloading::Library;
use nvidia_video_codec_sdk::sys::nvEncodeAPI::*;
use std::{ffi::c_void, io, mem::MaybeUninit, ptr};
use yuv::{BufferStoreMut, YuvBiPlanarImageMut, YuvConversionMode, YuvRange, YuvStandardMatrix};

type Handle = *mut c_void;
type DestroyContext = unsafe extern "system" fn(Handle) -> i32;
const FORMAT: NV_ENC_BUFFER_FORMAT = NV_ENC_BUFFER_FORMAT::NV_ENC_BUFFER_FORMAT_NV12;
const TUNING: NV_ENC_TUNING_INFO = NV_ENC_TUNING_INFO::NV_ENC_TUNING_INFO_ULTRA_LOW_LATENCY;
const MAX_OUTPUT: usize = 4 * 1024 * 1024 - 256;

#[cfg(target_os = "linux")]
fn driver(linux: &str, _: &str) -> io::Result<Library> {
    // SAFETY: private callers pass fixed sonames of the system driver.
    unsafe { Library::new(linux) }.map_err(io::Error::other)
}

#[cfg(windows)]
fn driver(_: &str, windows: &str) -> io::Result<Library> {
    use libloading::os::windows::{LOAD_LIBRARY_SEARCH_SYSTEM32, Library as WinLib};
    // SAFETY: restrict loading to the OS driver directory, never the download folder.
    unsafe { WinLib::load_with_flags(windows, LOAD_LIBRARY_SEARCH_SYSTEM32) }
        .map(Into::into)
        .map_err(io::Error::other)
}

fn nv(status: NVENCSTATUS) -> io::Result<()> {
    match status {
        NVENCSTATUS::NV_ENC_SUCCESS => Ok(()),
        _ => Err(io::Error::other(format!("NVENC: {status:?}"))),
    }
}

fn cuda(status: i32) -> io::Result<()> {
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::other(format!("CUDA: {status}")))
    }
}

fn required<T>(f: Option<T>) -> io::Result<T> {
    f.ok_or_else(|| io::Error::new(io::ErrorKind::Unsupported, "NVENC API unavailable"))
}

struct Context {
    ptr: Handle,
    destroy: DestroyContext,
    _lib: Library,
}

impl Context {
    fn new() -> io::Result<Self> {
        let lib = driver("libcuda.so.1", "nvcuda.dll")?;
        // SAFETY: these are the CUDA Driver API's stable C signatures. Each
        // symbol is used only while lib is held. cuCtxCreate_v2 pushes the
        // new context on this worker, and Drop releases it on the same thread.
        unsafe {
            let init = lib
                .get::<unsafe extern "system" fn(u32) -> i32>(b"cuInit\0")
                .map_err(io::Error::other)?;
            let device_get = lib
                .get::<unsafe extern "system" fn(*mut i32, i32) -> i32>(b"cuDeviceGet\0")
                .map_err(io::Error::other)?;
            let create = lib
                .get::<unsafe extern "system" fn(*mut Handle, u32, i32) -> i32>(b"cuCtxCreate_v2\0")
                .map_err(io::Error::other)?;
            let destroy = *lib
                .get::<DestroyContext>(b"cuCtxDestroy_v2\0")
                .map_err(io::Error::other)?;
            cuda(init(0))?;
            let mut device = 0;
            cuda(device_get(&mut device, 0))?;
            let mut ptr = ptr::null_mut();
            cuda(create(&mut ptr, 0, device))?;
            Ok(Self {
                ptr,
                destroy,
                _lib: lib,
            })
        }
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        // SAFETY: the encoder and buffers have already been released.
        unsafe {
            (self.destroy)(self.ptr);
        }
    }
}

pub struct NvEncoder {
    width: u32,
    height: u32,
    fps: u32,
    frame: u32,
    api: NV_ENCODE_API_FUNCTION_LIST,
    // Keep an opaque copy of the exact preset, without retaining pointers
    // into the startup stack or assuming every SDK enum was initialized.
    preset: MaybeUninit<NV_ENC_PRESET_CONFIG>,
    handle: Handle,
    input: Handle,
    output: Handle,
    _lib: Library,
    _context: Context,
}

impl NvEncoder {
    pub fn new(width: u32, height: u32, fps: u32, bitrate: u32) -> io::Result<Self> {
        if width < 64
            || height < 64
            || width > 4096
            || height > 4096
            || width % 2 != 0
            || height % 2 != 0
            || !(1..=240).contains(&fps)
            || bitrate < fps
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let context = Context::new()?;
        let lib = driver("libnvidia-encode.so.1", "nvEncodeAPI64.dll")?;
        let mut api = NV_ENCODE_API_FUNCTION_LIST {
            version: NV_ENCODE_API_FUNCTION_LIST_VER,
            ..Default::default()
        };
        // SAFETY: the versioned table contains optional C function pointers.
        // Every call below checks presence; the library outlives the session.
        unsafe {
            let create = lib
                .get::<unsafe extern "system" fn(*mut NV_ENCODE_API_FUNCTION_LIST) -> NVENCSTATUS>(
                    b"NvEncodeAPICreateInstance\0",
                )
                .map_err(io::Error::other)?;
            nv(create(&mut api))?;
        }
        let mut this = Self {
            width,
            height,
            fps,
            frame: 0,
            api,
            preset: MaybeUninit::zeroed(),
            handle: ptr::null_mut(),
            input: ptr::null_mut(),
            output: ptr::null_mut(),
            _lib: lib,
            _context: context,
        };
        this.initialize(bitrate)?;
        Ok(this)
    }

    fn initialize(&mut self, bitrate: u32) -> io::Result<()> {
        let api = &self.api;
        let fps = self.fps;
        let mut open = NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS {
            version: NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS_VER,
            deviceType: NV_ENC_DEVICE_TYPE::NV_ENC_DEVICE_TYPE_CUDA,
            device: self._context.ptr,
            apiVersion: NVENCAPI_VERSION,
            ..Default::default()
        };
        // SAFETY: the live context belongs to this thread. Config and all
        // pointers passed to initialization remain live through the call.
        // Use MaybeUninit for structs with enums where zero is not a valid
        // Rust discriminant but is required in the driver's output buffers.
        unsafe {
            required(api.nvEncDestroyEncoder)?;
            required(api.nvEncDestroyInputBuffer)?;
            required(api.nvEncDestroyBitstreamBuffer)?;
            nv(required(api.nvEncOpenEncodeSessionEx)?(
                &mut open,
                &mut self.handle,
            ))?;
            let raw = self.preset.as_mut_ptr();
            (*raw).version = NV_ENC_PRESET_CONFIG_VER;
            (*raw).presetCfg.version = NV_ENC_CONFIG_VER;
            nv(required(api.nvEncGetEncodePresetConfigEx)?(
                self.handle,
                NV_ENC_CODEC_H264_GUID,
                NV_ENC_PRESET_P1_GUID,
                TUNING,
                raw,
            ))?;
            let config = &raw mut (*raw).presetCfg;
            (*config).gopLength = fps * 2;
            (*config).frameIntervalP = 1;
            (*config).profileGUID = NV_ENC_H264_PROFILE_HIGH_GUID;
            let rc = &mut (*config).rcParams;
            rc.rateControlMode = NV_ENC_PARAMS_RC_MODE::NV_ENC_PARAMS_RC_CBR;
            rc.set_enableLookahead(0);
            rc.lookaheadDepth = 0;
            rc.set_zeroReorderDelay(1);
            let h264 = &mut (*config).encodeCodecConfig.h264Config;
            h264.idrPeriod = fps * 2;
            // At 144 Hz the viewer has only 6.94 ms to decode to RGB.
            // Use the lighter entropy mode for the high-FPS preset.
            if fps > 60 {
                h264.entropyCodingMode =
                    NV_ENC_H264_ENTROPY_CODING_MODE::NV_ENC_H264_ENTROPY_CODING_MODE_CAVLC;
            }
            h264.set_repeatSPSPPS(1);
            let mut preset = self.preset;
            let mut init = self.params(&mut preset, bitrate);
            nv(required(api.nvEncInitializeEncoder)?(
                self.handle,
                &mut init,
            ))?;
            let mut input = NV_ENC_CREATE_INPUT_BUFFER {
                version: NV_ENC_CREATE_INPUT_BUFFER_VER,
                width: self.width,
                height: self.height,
                bufferFmt: FORMAT,
                ..Default::default()
            };
            nv(required(api.nvEncCreateInputBuffer)?(
                self.handle,
                &mut input,
            ))?;
            self.input = input.inputBuffer;
            let mut output = NV_ENC_CREATE_BITSTREAM_BUFFER {
                version: NV_ENC_CREATE_BITSTREAM_BUFFER_VER,
                ..Default::default()
            };
            nv(required(api.nvEncCreateBitstreamBuffer)?(
                self.handle,
                &mut output,
            ))?;
            self.output = output.bitstreamBuffer;
        }
        Ok(())
    }

    fn params(
        &self,
        preset: &mut MaybeUninit<NV_ENC_PRESET_CONFIG>,
        bitrate: u32,
    ) -> NV_ENC_INITIALIZE_PARAMS {
        // SAFETY: only called after nvEncGetEncodePresetConfigEx succeeded.
        // The config pointer refers to a local copy of the preset that
        // outlives the immediate synchronous SDK call.
        let config = unsafe {
            let config = &raw mut (*preset.as_mut_ptr()).presetCfg;
            let rc = &mut (*config).rcParams;
            rc.averageBitRate = bitrate;
            rc.maxBitRate = bitrate;
            rc.vbvBufferSize = (bitrate / self.fps).saturating_mul(2);
            rc.vbvInitialDelay = rc.vbvBufferSize;
            config
        };
        NV_ENC_INITIALIZE_PARAMS {
            version: NV_ENC_INITIALIZE_PARAMS_VER,
            encodeGUID: NV_ENC_CODEC_H264_GUID,
            presetGUID: NV_ENC_PRESET_P1_GUID,
            encodeWidth: self.width,
            encodeHeight: self.height,
            darWidth: self.width,
            darHeight: self.height,
            frameRateNum: self.fps,
            frameRateDen: 1,
            enablePTD: 1,
            encodeConfig: config,
            tuningInfo: TUNING,
            ..Default::default()
        }
    }

    pub fn set_bitrate(&mut self, bitrate: u32) -> io::Result<()> {
        if bitrate < self.fps {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let reconfigure = required(self.api.nvEncReconfigureEncoder)?;
        let mut preset = self.preset;
        let mut params = NV_ENC_RECONFIGURE_PARAMS {
            version: NV_ENC_RECONFIGURE_PARAMS_VER,
            reInitEncodeParams: self.params(&mut preset, bitrate),
            // Leave resetEncoder and forceIDR clear to preserve predictions.
            ..Default::default()
        };
        // SAFETY: same capture thread and live encoder, between frames with
        // no outstanding bitstream or input locks.
        unsafe { nv(reconfigure(self.handle, &mut params)) }
    }

    pub fn encode(&mut self, frame: &RgbImage) -> io::Result<Vec<u8>> {
        if frame.dimensions() != (self.width, self.height) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let api = &self.api;
        let mut input = NV_ENC_LOCK_INPUT_BUFFER {
            version: NV_ENC_LOCK_INPUT_BUFFER_VER,
            inputBuffer: self.input,
            ..Default::default()
        };
        let unlock_input = required(api.nvEncUnlockInputBuffer)?;
        let unlock_output = required(api.nvEncUnlockBitstream)?;
        // SAFETY: one synchronous operation per allocated input/output pair.
        // All views into driver memory are scoped to their respective locks.
        unsafe {
            nv(required(api.nvEncLockInputBuffer)?(self.handle, &mut input))?;
            let converted =
                if input.bufferDataPtr.is_null() || input.pitch < self.width || input.pitch > 65536
                {
                    Err(io::Error::other("invalid NV12 input layout"))
                } else {
                    let size = (input.pitch * self.height) as usize;
                    // Locked driver storage may be uninitialized, including
                    // row padding. Initialize it before borrowing a u8 slice.
                    ptr::write_bytes(input.bufferDataPtr.cast::<u8>(), 0, size + size / 2);
                    let data = std::slice::from_raw_parts_mut(
                        input.bufferDataPtr.cast::<u8>(),
                        size + size / 2,
                    );
                    let (y, uv) = data.split_at_mut(size);
                    let mut planes = YuvBiPlanarImageMut {
                        y_plane: BufferStoreMut::Borrowed(y),
                        y_stride: input.pitch,
                        uv_plane: BufferStoreMut::Borrowed(uv),
                        uv_stride: input.pitch,
                        width: self.width,
                        height: self.height,
                    };
                    yuv::rgb_to_yuv_nv12(
                        &mut planes,
                        frame.as_raw(),
                        self.width * 3,
                        YuvRange::Limited,
                        YuvStandardMatrix::Bt601,
                        YuvConversionMode::Balanced,
                    )
                    .map_err(io::Error::other)
                };
            nv(unlock_input(self.handle, self.input))?;
            converted?;
            let mut pic = MaybeUninit::<NV_ENC_PIC_PARAMS>::zeroed();
            let p = pic.as_mut_ptr();
            (*p).version = NV_ENC_PIC_PARAMS_VER;
            (*p).inputWidth = self.width;
            (*p).inputHeight = self.height;
            (*p).inputPitch = input.pitch;
            (*p).inputBuffer = self.input;
            (*p).outputBitstream = self.output;
            (*p).bufferFmt = FORMAT;
            (*p).pictureStruct = NV_ENC_PIC_STRUCT::NV_ENC_PIC_STRUCT_FRAME;
            (*p).frameIdx = self.frame;
            (*p).inputTimeStamp = u64::from(self.frame);
            nv(required(api.nvEncEncodePicture)?(self.handle, p))?;
            self.frame = self.frame.wrapping_add(1);
            let mut output = MaybeUninit::<NV_ENC_LOCK_BITSTREAM>::zeroed();
            let out = output.as_mut_ptr();
            (*out).version = NV_ENC_LOCK_BITSTREAM_VER;
            (*out).outputBitstream = self.output;
            nv(required(api.nvEncLockBitstream)?(self.handle, out))?;
            let len = (*out).bitstreamSizeInBytes as usize;
            let data = (*out).bitstreamBufferPtr.cast::<u8>();
            let result = if data.is_null() || !(1..=MAX_OUTPUT).contains(&len) {
                Err(io::Error::other("invalid NVENC output length"))
            } else {
                Ok(std::slice::from_raw_parts(data, len).to_vec())
            };
            nv(unlock_output(self.handle, self.output))?;
            result
        }
    }
}

impl Drop for NvEncoder {
    fn drop(&mut self) {
        // SAFETY: these handles were assigned only after allocation. Reverse
        // the acquisition order, including for partial initialization.
        unsafe {
            if !self.output.is_null()
                && let Some(f) = self.api.nvEncDestroyBitstreamBuffer
            {
                f(self.handle, self.output);
            }
            if !self.input.is_null()
                && let Some(f) = self.api.nvEncDestroyInputBuffer
            {
                f(self.handle, self.input);
            }
            if !self.handle.is_null()
                && let Some(f) = self.api.nvEncDestroyEncoder
            {
                f(self.handle);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "requires an NVIDIA driver and supported GPU"]
    fn hardware_roundtrip() {
        use openh264::formats::YUVSource;
        let mut enc = NvEncoder::new(1280, 720, 60, 8_000_000).unwrap();
        let mut dec = openh264::decoder::Decoder::new().unwrap();
        for n in 0..5 {
            if n == 2 {
                // Simulate an older driver with no dynamic rate control.
                enc.api.nvEncReconfigureEncoder = None;
                assert_eq!(
                    enc.set_bitrate(4_000_000).unwrap_err().kind(),
                    io::ErrorKind::Unsupported
                );
            }
            let frame = RgbImage::from_pixel(1280, 720, image::Rgb([30, 80, 120 + n * 10]));
            let bytes = enc.encode(&frame).unwrap();
            let image = dec.decode(&bytes).unwrap().unwrap();
            assert_eq!(image.dimensions(), (1280, 720));
        }
    }
}
