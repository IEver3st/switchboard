use std::fs::File;
use std::mem::ManuallyDrop;
use std::os::windows::fs::FileExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, anyhow, bail};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};
use windows::core::GUID;

use crate::mf;
use crate::mp4::AacTrack;

const AAC_DECODER: GUID = GUID::from_u128(0x32d186a7_218f_4c75_8876_dd77273a8999);
const READ_BYTES: usize = 1 << 20;
const LEAD_IN: usize = 2;
const PACKETS_PER_PART: usize = 12_000;

struct Decoder {
    mft: IMFTransform,
    output: IMFSample,
    pcm: IMFMediaBuffer,
    channels: usize,
}

impl Decoder {
    fn open(track: &AacTrack) -> Result<Decoder> {
        unsafe {
            let mft: IMFTransform = CoCreateInstance(&AAC_DECODER, None, CLSCTX_INPROC_SERVER).context("AAC decoder")?;
            let input = MFCreateMediaType()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
            input.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
            input.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, track.rate)?;
            input.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, track.channels)?;
            let mut user = vec![0u8; 12];
            user[2] = 0xfe;
            user.extend_from_slice(&track.config);
            input.SetBlob(&MF_MT_USER_DATA, &user)?;
            mft.SetInputType(0, &input, 0)?;
            let mut index = 0;
            let output = loop {
                let t = mft.GetOutputAvailableType(0, index)?;
                if t.GetGUID(&MF_MT_SUBTYPE)? == MFAudioFormat_Float {
                    break t;
                }
                index += 1;
            };
            mft.SetOutputType(0, &output, 0)?;
            let set = mft.GetOutputCurrentType(0)?;
            if set.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)? != track.rate {
                bail!("the decoder changes the sample rate");
            }
            let channels = set.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)?.max(1) as usize;
            let pcm = MFCreateMemoryBuffer(mft.GetOutputStreamInfo(0)?.cbSize.max(1 << 16))?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&pcm)?;
            Ok(Decoder { mft, output: sample, pcm, channels })
        }
    }

    fn send(&self, packet: &[u8], time_hns: i64) -> Result<()> {
        unsafe {
            let buffer = MFCreateMemoryBuffer(packet.len() as u32)?;
            let mut to = std::ptr::null_mut();
            buffer.Lock(&mut to, None, None)?;
            std::ptr::copy_nonoverlapping(packet.as_ptr(), to, packet.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(packet.len() as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(time_hns)?;
            self.mft.ProcessInput(0, &sample, 0)?;
        }
        Ok(())
    }

    fn receive(&self, scratch: &mut Vec<f32>) -> Result<Option<i64>> {
        unsafe {
            self.pcm.SetCurrentLength(0)?;
            let mut out = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(Some(self.output.clone())),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            };
            let mut status = 0;
            let result = self.mft.ProcessOutput(0, std::slice::from_mut(&mut out), &mut status);
            drop(ManuallyDrop::into_inner(out.pSample));
            drop(ManuallyDrop::into_inner(out.pEvents));
            match result {
                Ok(()) => {
                    mf::with_bytes(&self.output, |b| mf::f32s(b, scratch))?;
                    Ok(Some(self.output.GetSampleTime()?))
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(None),
                Err(e) => Err(anyhow!("audio decode failed: {}", e.message())),
            }
        }
    }
}

fn decode_part(path: &Path, track: &AacTrack, range: std::ops::Range<usize>, cancel: &AtomicBool, take: &mut dyn FnMut(i64, &[f32], usize)) -> Result<()> {
    mf::init_thread();
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
    let file = File::open(path)?;
    let decoder = Decoder::open(track)?;
    let (mut bytes, mut pcm) = (Vec::new(), Vec::new());
    let first_time = track.packets[range.start].time;
    let mut i = range.start.saturating_sub(LEAD_IN);
    while i < range.end {
        if cancel.load(Ordering::Relaxed) {
            bail!("cancelled");
        }
        let start = track.packets[i].offset;
        let mut end = i;
        let mut len = 0usize;
        while end < range.end && track.packets[end].offset == start + len as u64 && len < READ_BYTES {
            len += track.packets[end].size as usize;
            end += 1;
        }
        bytes.resize(len, 0);
        let mut filled = 0;
        while filled < len {
            match file.seek_read(&mut bytes[filled..], start + filled as u64)? {
                0 => bail!("the file ends early"),
                n => filled += n,
            }
        }
        for p in &track.packets[i..end] {
            let at = (p.offset - start) as usize;
            let hns = (p.time as i128 * 10_000_000 / track.rate as i128) as i64;
            decoder.send(&bytes[at..at + p.size as usize], hns)?;
            while let Some(time) = decoder.receive(&mut pcm)? {
                let frame = (time as i128 * track.rate as i128 + 5_000_000).div_euclid(10_000_000) as i64;
                if frame >= first_time {
                    take(frame + track.start_frames, &pcm, decoder.channels);
                }
            }
        }
        i = end;
    }
    Ok(())
}

pub fn parts(track: &AacTrack, most: usize) -> Vec<std::ops::Range<usize>> {
    let n = track.packets.len();
    let count = n.div_ceil(PACKETS_PER_PART).clamp(1, most.max(1));
    (0..count).map(|k| n * k / count..n * (k + 1) / count).filter(|r| !r.is_empty()).collect()
}

pub fn decode<T: Send>(
    path: &Path,
    track: &AacTrack,
    range: std::ops::Range<usize>,
    cancel: &AtomicBool,
    mut state: T,
    add: impl Fn(&mut T, i64, &[f32], usize),
) -> Result<T> {
    decode_part(path, track, range, cancel, &mut |at, pcm, channels| add(&mut state, at, pcm, channels))?;
    Ok(state)
}
