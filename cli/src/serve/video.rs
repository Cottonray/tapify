//! VideoToolbox: IOSurface in, H.264 (or JPEG) packets out.
//!
//! H.264 packets are what the browser player already takes from scrcpy: `'H'`, flags,
//! then Annex-B data. JPEG is for browsers without WebCodecs (plain-HTTP intranets) and is
//! sent as it is.

use super::link::{Codec, Packet};
use anyhow::{bail, Result};
use std::ffi::c_void;
use std::sync::Arc;
use std::time::Instant;

pub type Sink = Arc<dyn Fn(Packet) + Send + Sync>;

const F_CONFIG: u8 = 1;
const F_KEY: u8 = 2;
const F_SESSION: u8 = 4;

type Ref = *const c_void;
type Callback = unsafe extern "C" fn(*mut c_void, *mut c_void, i32, u32, Ref);

#[repr(C)]
#[derive(Clone, Copy)]
struct CMTime {
    value: i64,
    timescale: i32,
    flags: u32,
    epoch: i64,
}
const INVALID: CMTime = CMTime { value: 0, timescale: 0, flags: 0, epoch: 0 };

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFBooleanTrue: Ref;
    static kCFBooleanFalse: Ref;
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;
    fn CFRelease(r: Ref);
    fn CFNumberCreate(a: Ref, kind: isize, value: *const c_void) -> Ref;
    fn CFDictionaryCreate(a: Ref, k: *const Ref, v: *const Ref, n: isize, kc: *const c_void, vc: *const c_void) -> Ref;
}
#[link(name = "CoreVideo", kind = "framework")]
unsafe extern "C" {
    static kCVPixelBufferIOSurfacePropertiesKey: Ref;
    fn CVPixelBufferCreate(a: Ref, w: usize, h: usize, format: u32, attributes: Ref, out: *mut Ref) -> i32;
    fn CVPixelBufferLockBaseAddress(b: Ref, flags: u64) -> i32;
    fn CVPixelBufferUnlockBaseAddress(b: Ref, flags: u64) -> i32;
    fn CVPixelBufferGetBaseAddress(b: Ref) -> *mut c_void;
    fn CVPixelBufferGetBytesPerRow(b: Ref) -> usize;
    fn CVPixelBufferCreateWithIOSurface(a: Ref, surface: Ref, attributes: Ref, out: *mut Ref) -> i32;
}
#[link(name = "CoreMedia", kind = "framework")]
unsafe extern "C" {
    fn CMSampleBufferGetDataBuffer(s: Ref) -> Ref;
    fn CMSampleBufferGetFormatDescription(s: Ref) -> Ref;
    fn CMBlockBufferGetDataLength(b: Ref) -> usize;
    fn CMBlockBufferCopyDataBytes(b: Ref, offset: usize, len: usize, out: *mut u8) -> i32;
    fn CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
        d: Ref, index: usize, set: *mut *const u8, size: *mut usize, count: *mut usize, header: *mut i32,
    ) -> i32;
}
#[link(name = "VideoToolbox", kind = "framework")]
unsafe extern "C" {
    static kVTVideoEncoderSpecification_EnableLowLatencyRateControl: Ref;
    static kVTCompressionPropertyKey_RealTime: Ref;
    static kVTCompressionPropertyKey_AllowFrameReordering: Ref;
    static kVTCompressionPropertyKey_ProfileLevel: Ref;
    static kVTProfileLevel_H264_High_AutoLevel: Ref;
    static kVTCompressionPropertyKey_AverageBitRate: Ref;
    static kVTCompressionPropertyKey_MaxKeyFrameInterval: Ref;
    static kVTCompressionPropertyKey_ExpectedFrameRate: Ref;
    static kVTCompressionPropertyKey_Quality: Ref;
    static kVTEncodeFrameOptionKey_ForceKeyFrame: Ref;
    fn VTCompressionSessionCreate(
        a: Ref, w: i32, h: i32, codec: u32, spec: Ref, source: Ref, da: Ref, cb: Callback, ctx: *mut c_void, out: *mut Ref,
    ) -> i32;
    fn VTSessionSetProperty(s: Ref, key: Ref, value: Ref) -> i32;
    fn VTCompressionSessionEncodeFrame(s: Ref, image: Ref, pts: CMTime, dur: CMTime, props: Ref, ctx: *mut c_void, flags: *mut u32) -> i32;
    fn VTCompressionSessionCompleteFrames(s: Ref, until: CMTime) -> i32;
    fn VTCompressionSessionInvalidate(s: Ref);
}

fn dictionary(key: Ref, value: Ref) -> Ref {
    // SAFETY: one CF key and one CF value, retained by the dictionary.
    unsafe {
        CFDictionaryCreate(
            std::ptr::null(), &key, &value, 1,
            &raw const kCFTypeDictionaryKeyCallBacks, &raw const kCFTypeDictionaryValueCallBacks,
        )
    }
}

struct Output {
    codec: Codec,
    points: (f64, f64),
    sink: Sink,
}

pub struct Encoder {
    session: Ref,
    output: *mut Output,
    started: Instant,
}
// SAFETY: a VTCompressionSession may be used from any thread, one at a time.
unsafe impl Send for Encoder {}

impl Encoder {
    /// `pixels` is the framebuffer; what goes out is half of it (a third for JPEG), which is
    /// already more than a browser panel shows.
    pub fn new(codec: Codec, pixels: (f64, f64), points: (f64, f64), sink: Sink) -> Result<Encoder> {
        let divide = match codec {
            Codec::H264 => 2.0,
            Codec::Jpeg => 3.0,
        };
        let even = |v: f64| ((v / divide / 2.0).round() as i32) * 2;
        Self::sized(codec, (even(pixels.0), even(pixels.1)), 3_200_000, points, sink)
    }

    /// `size` is what goes out, in even numbers.
    pub fn sized(codec: Codec, size: (i32, i32), bit_rate: i32, points: (f64, f64), sink: Sink) -> Result<Encoder> {
        let fourcc = match codec {
            Codec::H264 => u32::from_be_bytes(*b"avc1"),
            Codec::Jpeg => u32::from_be_bytes(*b"jpeg"),
        };
        let output = Box::into_raw(Box::new(Output { codec, points, sink }));
        let mut session: Ref = std::ptr::null();
        // SAFETY: plain C calls; `output` outlives the session (see Drop).
        unsafe {
            let spec = match codec {
                Codec::H264 => dictionary(kVTVideoEncoderSpecification_EnableLowLatencyRateControl, kCFBooleanTrue),
                Codec::Jpeg => std::ptr::null(),
            };
            let status = VTCompressionSessionCreate(
                std::ptr::null(), size.0, size.1, fourcc, spec, std::ptr::null(), std::ptr::null(),
                encoded, output.cast(), &mut session,
            );
            if !spec.is_null() {
                CFRelease(spec);
            }
            if status != 0 {
                drop(Box::from_raw(output));
                bail!("VideoToolbox has no {codec:?} encoder ({status})");
            }
            let set = |key: Ref, value: Ref| VTSessionSetProperty(session, key, value);
            let number = |key: Ref, value: i32| {
                let n = CFNumberCreate(std::ptr::null(), 3, (&raw const value).cast()); // kCFNumberSInt32Type
                set(key, n);
                CFRelease(n);
            };
            set(kVTCompressionPropertyKey_RealTime, kCFBooleanTrue);
            match codec {
                Codec::H264 => {
                    set(kVTCompressionPropertyKey_AllowFrameReordering, kCFBooleanFalse);
                    set(kVTCompressionPropertyKey_ProfileLevel, kVTProfileLevel_H264_High_AutoLevel);
                    number(kVTCompressionPropertyKey_AverageBitRate, bit_rate);
                    number(kVTCompressionPropertyKey_ExpectedFrameRate, 60);
                    // Key frames come when a viewer needs one; this is only a backstop.
                    number(kVTCompressionPropertyKey_MaxKeyFrameInterval, 600);
                }
                Codec::Jpeg => {
                    let quality = 0.5f32;
                    let n = CFNumberCreate(std::ptr::null(), 5, (&raw const quality).cast()); // kCFNumberFloat32Type
                    set(kVTCompressionPropertyKey_Quality, n);
                    CFRelease(n);
                }
            }
        }
        Ok(Encoder { session, output, started: Instant::now() })
    }

    /// `surface` is an IOSurfaceRef, borrowed for the call.
    pub fn encode(&mut self, surface: Ref, key: bool) -> Result<()> {
        // SAFETY: the pixel buffer retains the surface and the session retains the buffer.
        unsafe {
            let mut image: Ref = std::ptr::null();
            let status = CVPixelBufferCreateWithIOSurface(std::ptr::null(), surface, std::ptr::null(), &mut image);
            if status != 0 {
                bail!("the framebuffer cannot be read ({status})");
            }
            self.send(image, key)
        }
    }

    /// Encodes a picture that `line` paints: it gets the number of a row and the row, in BGRA.
    pub fn draw(&mut self, (w, h): (usize, usize), key: bool, line: impl Fn(usize, &mut [u32])) -> Result<()> {
        // SAFETY: rows are written inside the locked buffer, which has `h` of them, each at least `w` pixels long.
        unsafe {
            let empty = CFDictionaryCreate(
                std::ptr::null(), std::ptr::null(), std::ptr::null(), 0,
                &raw const kCFTypeDictionaryKeyCallBacks, &raw const kCFTypeDictionaryValueCallBacks,
            );
            let attributes = dictionary(kCVPixelBufferIOSurfacePropertiesKey, empty);
            let mut image: Ref = std::ptr::null();
            let status = CVPixelBufferCreate(std::ptr::null(), w, h, u32::from_be_bytes(*b"BGRA"), attributes, &mut image);
            CFRelease(attributes);
            CFRelease(empty);
            if status != 0 || CVPixelBufferLockBaseAddress(image, 0) != 0 {
                bail!("no picture buffer ({status})");
            }
            let (base, stride) = (CVPixelBufferGetBaseAddress(image).cast::<u8>(), CVPixelBufferGetBytesPerRow(image));
            for y in 0..h {
                line(y, std::slice::from_raw_parts_mut(base.add(y * stride).cast(), w));
            }
            CVPixelBufferUnlockBaseAddress(image, 0);
            self.send(image, key)
        }
    }

    /// SAFETY: `image` is a CVPixelBuffer whose ownership is given away.
    unsafe fn send(&mut self, image: Ref, key: bool) -> Result<()> {
        // SAFETY: the session retains what it needs of the buffer.
        unsafe {
            let options = if key { dictionary(kVTEncodeFrameOptionKey_ForceKeyFrame, kCFBooleanTrue) } else { std::ptr::null() };
            let now = CMTime { value: self.started.elapsed().as_micros() as i64, timescale: 1_000_000, flags: 1, epoch: 0 };
            let mut flags = 0;
            let status = VTCompressionSessionEncodeFrame(self.session, image, now, INVALID, options, std::ptr::null_mut(), &mut flags);
            CFRelease(image);
            if !options.is_null() {
                CFRelease(options);
            }
            if status != 0 {
                bail!("encoding failed ({status})");
            }
        }
        Ok(())
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: after CompleteFrames and Invalidate no callback can still use `output`.
        unsafe {
            VTCompressionSessionCompleteFrames(self.session, INVALID);
            VTCompressionSessionInvalidate(self.session);
            CFRelease(self.session);
            drop(Box::from_raw(self.output));
        }
    }
}

unsafe extern "C" fn encoded(ctx: *mut c_void, _: *mut c_void, status: i32, _: u32, sample: Ref) {
    if status != 0 || sample.is_null() {
        return; // a dropped frame; the next one is on its way
    }
    // SAFETY: `ctx` is the Output of a live session, `sample` is valid for the call.
    unsafe {
        let out = &*ctx.cast::<Output>();
        let block = CMSampleBufferGetDataBuffer(sample);
        if block.is_null() {
            return;
        }
        let mut data = vec![0u8; CMBlockBufferGetDataLength(block)];
        if CMBlockBufferCopyDataBytes(block, 0, data.len(), data.as_mut_ptr()) != 0 {
            return;
        }
        match out.codec {
            Codec::Jpeg => (out.sink)(Packet { codec: Codec::Jpeg, key: true, data }),
            Codec::H264 => {
                let Some(key) = to_annex_b(&mut data) else { return };
                if key {
                    let mut session = vec![b'H', F_SESSION];
                    session.extend((out.points.0.round() as i32).to_be_bytes());
                    session.extend((out.points.1.round() as i32).to_be_bytes());
                    let mut config = vec![b'H', F_CONFIG];
                    for i in 0..2 {
                        let (mut set, mut len) = (std::ptr::null(), 0);
                        let d = CMSampleBufferGetFormatDescription(sample);
                        if CMVideoFormatDescriptionGetH264ParameterSetAtIndex(d, i, &mut set, &mut len, std::ptr::null_mut(), std::ptr::null_mut()) != 0 {
                            return;
                        }
                        config.extend([0, 0, 0, 1]);
                        config.extend(std::slice::from_raw_parts(set, len));
                    }
                    (out.sink)(Packet { codec: Codec::H264, key: true, data: session });
                    (out.sink)(Packet { codec: Codec::H264, key: false, data: config });
                }
                let mut packet = Vec::with_capacity(data.len() + 2);
                packet.extend([b'H', if key { F_KEY } else { 0 }]);
                packet.extend(data);
                (out.sink)(Packet { codec: Codec::H264, key: false, data: packet });
            }
        }
    }
}

/// Turn 4-byte NAL lengths into start codes in place. Returns whether it holds an IDR slice.
fn to_annex_b(data: &mut [u8]) -> Option<bool> {
    let (mut at, mut key) = (0, false);
    while at + 4 < data.len() {
        let len = u32::from_be_bytes(data[at..at + 4].try_into().ok()?) as usize;
        data[at..at + 4].copy_from_slice(&[0, 0, 0, 1]);
        key |= data[at + 4] & 31 == 5;
        at = at.checked_add(4)?.checked_add(len)?;
    }
    (at == data.len()).then_some(key)
}

#[cfg(test)]
mod tests {
    #[test]
    fn lengths_become_start_codes() {
        let mut d = vec![0, 0, 0, 2, 0x06, 9, 0, 0, 0, 3, 0x65, 1, 2];
        assert_eq!(super::to_annex_b(&mut d), Some(true));
        assert_eq!(d, [0, 0, 0, 1, 0x06, 9, 0, 0, 0, 1, 0x65, 1, 2]);
        assert_eq!(super::to_annex_b(&mut [0, 0, 0, 9, 0x41, 1]), None);
    }
}
