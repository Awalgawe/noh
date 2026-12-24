//! Streaming media inspection shared by the engine and GUI.
use crate::{Result, command};
use std::path::Path;

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct MediaInfo {
    pub seconds: f64,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub audio: bool,
    pub(crate) display_width: f64,
    pub(crate) display_height: f64,
    pub(crate) signature: String,
    pub(crate) frames: usize,
    pub(crate) step: i64,
    pub(crate) timescale: i64,
    pub(crate) fixed: bool,
    pub(crate) reordered: bool,
    pub(crate) decode_delay: i64,
    pub(crate) codec: String,
    pub(crate) square_pixels: bool,
    pub(crate) rotation: f64,
    pub(crate) description: String,
    /// Explicit PNG EXIF transform; JPEG transforms are applied by FFmpeg.
    #[serde(default)]
    pub(crate) image_orientation: u8,
}

impl MediaInfo {
    /// Source codec reported by media inspection, for adapter presentation.
    pub fn codec(&self) -> &str {
        &self.codec
    }
}

/// Header-only inspection used by a GUI background thread.
pub fn preview_info(ffmpeg: &Path, path: &Path) -> Result<MediaInfo> {
    quick_info(ffmpeg, path, true)
}

/// Decode exactly one still frame; duration belongs to an ordered occurrence.
pub(crate) fn image_info(ffmpeg: &Path, path: &Path) -> Result<MediaInfo> {
    image_info_inner(ffmpeg, path, None)
}

pub(crate) fn image_info_interruptible(
    ffmpeg: &Path,
    path: &Path,
    cancel: &std::sync::atomic::AtomicBool,
    deadline: std::time::Duration,
) -> Result<MediaInfo> {
    image_info_inner(ffmpeg, path, Some((cancel, deadline)))
}

fn image_info_inner(
    ffmpeg: &Path,
    path: &Path,
    interrupt: Option<(&std::sync::atomic::AtomicBool, std::time::Duration)>,
) -> Result<MediaInfo> {
    let probe = || -> Result<MediaInfo> {
        let codec = crate::images::codec(path)?;
        let orientation = if codec == "png" {
            crate::images::png_orientation(path)?
        } else {
            0
        };
        let mut cmd = command(ffmpeg);
        cmd.args([
            "-hide_banner",
            "-nostdin",
            "-xerror",
            "-err_detect",
            "explode",
        ])
        .args(crate::images::input_args(path, 25, 1)?)
        .args([
            "-map",
            "0:v:0",
            "-an",
            "-vf",
            &format!("{}showinfo", crate::images::orientation_filter(orientation)),
            "-frames:v",
            "1",
            "-f",
            "null",
            "-",
        ]);
        let (status, text) = if let Some((cancel, deadline)) = interrupt {
            crate::process::stream_interruptible(cmd, deadline, cancel, |_| Ok(()))?
        } else {
            crate::process::capture(cmd, std::time::Duration::from_secs(15), false)?
        };
        let geometry = text
            .lines()
            .filter(|line| line.contains("showinfo") && line.contains(" n:"))
            .find_map(|line| {
                let size = line
                    .split_whitespace()
                    .find_map(|field| field.strip_prefix("s:"))?;
                let (w, h) = size.split_once('x')?;
                Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?))
            });
        let Some((width, height)) = geometry.filter(|(w, h)| status.success() && *w > 0 && *h > 0)
        else {
            let mut error = crate::engine::EngineError::new(
                "error.image",
                "inspect_image",
                Some(path),
                "Cannot decode a PNG or JPEG image.",
            );
            error.technical = crate::engine::bounded(&text, 8192).into();
            return Err(error.into());
        };
        Ok(MediaInfo {
            width,
            height,
            display_width: f64::from(width),
            display_height: f64::from(height),
            fps: 25.0,
            step: 1,
            timescale: 25,
            fixed: true,
            square_pixels: true,
            codec: codec.into(),
            signature: format!("#image {codec} {width}x{height} orientation={orientation}\n"),
            image_orientation: orientation,
            ..Default::default()
        })
    };
    probe().map_err(|e| {
        e.downcast_ref::<crate::engine::EngineError>()
            .cloned()
            .unwrap_or_else(|| {
                crate::engine::EngineError::new("error.image", "inspect_image", Some(path), e)
            })
            .into()
    })
}
pub(crate) fn quick_info(ffmpeg: &Path, path: &Path, isolate: bool) -> Result<MediaInfo> {
    let mut cmd = command(ffmpeg);
    cmd.args(["-hide_banner", "-nostdin", "-i"])
        .arg(path)
        .args(["-map", "0:v:0?", "-frames:v", "0", "-an", "-f", "null", "-"]);
    let (status, text) = crate::process::capture(cmd, std::time::Duration::from_secs(15), isolate)?;
    let duration = text
        .lines()
        .find_map(|line| line.trim().strip_prefix("Duration: "))
        .and_then(|s| s.split(',').next())
        .and_then(parse_time)
        .ok_or("Video duration unavailable")?;
    if !status.success() || !text.contains("Video:") {
        return Err("This file contains no readable video".into());
    }
    let mut info = MediaInfo {
        seconds: duration,
        audio: text.contains("Audio:"),
        ..Default::default()
    };
    // The picture size, as the full inspection computes it: the GUI lays caption
    // effects out on the export canvas before any analysis.
    if let Some((width, height, pixel_aspect)) = log_geometry(&text) {
        info.width = width;
        info.height = height;
        info.display_width = f64::from(width) * pixel_aspect;
        info.display_height = f64::from(height);
        info.square_pixels = (pixel_aspect - 1.0).abs() < 1e-9;
        info.rotation = display_rotation(&text);
        if (info.rotation.rem_euclid(180.0) - 90.0).abs() < 0.01 {
            std::mem::swap(&mut info.display_width, &mut info.display_height);
        }
    }
    Ok(info)
}

/// The first video stream's coded size and pixel aspect from FFmpeg's input log
/// (`Video: h264 ..., yuv420p(...), 720x576 [SAR 16:15 DAR 4:3], ...`). An
/// unspecified SAR (absent or 0:1) is square, as FFmpeg treats it.
fn log_geometry(log: &str) -> Option<(u32, u32, f64)> {
    let line = log.lines().find(|l| l.contains("Video:"))?;
    let after = &line[line.find("Video:")? + "Video:".len()..];
    after.split(',').find_map(|field| {
        let mut words = field.split_whitespace();
        let (w, h) = words.next()?.split_once('x')?;
        let (w, h) = (w.parse::<u32>().ok()?, h.parse::<u32>().ok()?);
        if w == 0 || h == 0 {
            return None;
        }
        let sar = field
            .split_once("[SAR ")
            .and_then(|(_, rest)| rest.split_whitespace().next())
            .and_then(|s| s.split_once(':'))
            .and_then(|(a, b)| Some((a.parse::<u32>().ok()?, b.parse::<u32>().ok()?)))
            .filter(|(a, b)| *a > 0 && *b > 0)
            .map_or(1.0, |(a, b)| f64::from(a) / f64::from(b));
        Some((w, h, sar))
    })
}

/// The display matrix rotation FFmpeg reports (and autorotates by), in degrees.
fn display_rotation(log: &str) -> f64 {
    log.lines()
        .find_map(|line| {
            line.trim()
                .strip_prefix("displaymatrix: rotation of ")?
                .split_whitespace()
                .next()?
                .parse::<f64>()
                .ok()
        })
        .unwrap_or(0.0)
}

fn parse_time(text: &str) -> Option<f64> {
    let mut parts = text.split(':');
    let mut seconds = 0.0;
    for multiplier in [3600.0, 60.0, 1.0] {
        let value = parts.next()?.parse::<f64>().ok()?;
        if !value.is_finite() || value < 0.0 {
            return None;
        }
        seconds += value * multiplier;
    }
    (parts.next().is_none() && seconds.is_finite()).then_some(seconds)
}

struct PacketTimes {
    dts: i64,
    pts: i64,
    duration: i64,
    end: i64,
}

fn framehash_packet(line: &str) -> Result<(usize, PacketTimes)> {
    let mut fields = line.split(',').map(str::trim);
    let stream = fields.next().ok_or("Invalid framehash packet")?.parse()?;
    let dts = fields.next().ok_or("Invalid framehash packet")?.parse()?;
    let pts: i64 = fields.next().ok_or("Invalid framehash packet")?.parse()?;
    let duration = fields.next().ok_or("Invalid framehash packet")?.parse()?;
    let end = pts
        .checked_add(duration)
        .ok_or("Framehash packet timestamp exceeds the supported range")?;
    Ok((
        stream,
        PacketTimes {
            dts,
            pts,
            duration,
            end,
        },
    ))
}

/// The highest picture rate held over a quarter of a second, long enough for
/// timestamps rounded to the millisecond not to pass for a faster rate. Within
/// 1 % of the average, that rounding is all there is: the average is the rate.
fn peak_rate(mut times: Vec<i64>, time_base: f64, average: f64) -> f64 {
    times.sort_unstable();
    let mut peak = average;
    let mut last = 0;
    for (first, &start) in times.iter().enumerate() {
        let span = |at: usize| (times[at] as f64 - start as f64) * time_base;
        while last < times.len() && span(last) < 0.25 {
            last += 1;
        }
        if last == times.len() {
            break;
        }
        peak = peak.max((last - first) as f64 / span(last));
    }
    if peak <= average * 1.01 {
        average
    } else {
        peak
    }
}

#[cfg(test)]
fn packet_times(line: &str) -> Result<PacketTimes> {
    framehash_packet(line).map(|(_, packet)| packet)
}

#[derive(Clone, Debug)]
pub(crate) struct TimedMediaInfo {
    pub video: MediaInfo,
    /// The rate of the fastest quarter of a second: above `video.fps`, the
    /// average, when the rate varies.
    pub peak_fps: f64,
    /// First presented video PTS in the inspection's chosen time origin.
    pub video_start: f64,
    /// Greatest known video packet end. A zero final packet duration is not guessed.
    pub video_end: f64,
    /// First audio stream's first presented PTS in the same origin, if present.
    pub audio_start: Option<f64>,
    /// First audio stream's greatest known packet end, if present.
    pub audio_end: Option<f64>,
    pub audio_codec: Option<String>,
    /// Number of source audio streams reported in FFmpeg's input header.
    pub audio_streams: usize,
    /// Greatest known stream end measured from playback time zero.
    pub duration: f64,
    /// True when the last video presentation packet supplies no positive duration.
    pub unknown_final_duration: bool,
}

#[derive(Default)]
struct StreamTiming {
    time_base: Option<f64>,
    media_type: Option<String>,
    codec: Option<String>,
    first: i64,
    end: i64,
    last_pts: i64,
    last_duration: i64,
    packets: u64,
}

impl StreamTiming {
    fn push(&mut self, packet: PacketTimes) {
        if self.packets == 0 {
            self.first = packet.pts;
            self.end = packet.end;
            self.last_pts = packet.pts;
            self.last_duration = packet.duration;
        } else {
            self.first = self.first.min(packet.pts);
            self.end = self.end.max(packet.end);
            if packet.pts > self.last_pts {
                self.last_pts = packet.pts;
                self.last_duration = packet.duration;
            }
        }
        self.packets += 1;
    }
}

fn header_field(line: &str) -> Option<(usize, &str, &str)> {
    let rest = line.strip_prefix('#')?;
    let (key, rest) = rest.split_once(' ')?;
    let (index, value) = rest.split_once(':')?;
    Some((index.parse().ok()?, key, value.trim()))
}

fn parse_time_base(value: &str) -> Result<(f64, Option<i64>)> {
    let (numerator, denominator) = value.split_once('/').ok_or("Invalid stream time base")?;
    let numerator = numerator.parse::<i64>()?;
    let denominator = denominator.parse::<i64>()?;
    if numerator <= 0 || denominator <= 0 {
        return Err("Invalid stream time base".into());
    }
    Ok((
        numerator as f64 / denominator as f64,
        (numerator == 1).then_some(denominator),
    ))
}

fn header_audio_streams(log: &str) -> usize {
    let (mut input, mut count) = (false, 0);
    for line in log.lines() {
        if line.starts_with("Input #") {
            input = true;
        } else if line.starts_with("Output #") {
            input = false;
        } else if input && line.trim_start().starts_with("Stream #") && line.contains("Audio:") {
            count += 1;
        }
    }
    count
}

/// Exact duration from video packets; of the frames, only their times are kept.
pub(crate) fn inspect(ffmpeg: &Path, path: &Path) -> Result<MediaInfo> {
    Ok(inspect_streams(ffmpeg, path, false, false)?.video)
}

/// Stream video and the optional first audio timeline in FFmpeg's default
/// demux start-time origin. No timestamp reset is applied to either stream.
pub(crate) fn inspect_timed(ffmpeg: &Path, path: &Path) -> Result<TimedMediaInfo> {
    inspect_streams(ffmpeg, path, true, false)
}

pub(crate) fn inspect_timed_interruptible(
    ffmpeg: &Path,
    path: &Path,
    cancel: &std::sync::atomic::AtomicBool,
    deadline: std::time::Duration,
) -> Result<TimedMediaInfo> {
    inspect_streams_inner(ffmpeg, path, true, false, Some((cancel, deadline)))
}

/// Preserve the output container origin when measuring a selected interval.
/// Ordinary demuxing subtracts its first timestamp, hiding a leading cut gap.
pub(crate) fn inspect_timed_raw(ffmpeg: &Path, path: &Path) -> Result<TimedMediaInfo> {
    inspect_streams(ffmpeg, path, true, true)
}

fn inspect_streams(
    ffmpeg: &Path,
    path: &Path,
    with_audio: bool,
    raw_timestamps: bool,
) -> Result<TimedMediaInfo> {
    inspect_streams_inner(ffmpeg, path, with_audio, raw_timestamps, None)
}

fn inspect_streams_inner(
    ffmpeg: &Path,
    path: &Path,
    with_audio: bool,
    raw_timestamps: bool,
    interrupt: Option<(&std::sync::atomic::AtomicBool, std::time::Duration)>,
) -> Result<TimedMediaInfo> {
    let mut cmd = command(ffmpeg);
    cmd.args(["-hide_banner", "-nostdin", "-nostats"]);
    if raw_timestamps {
        cmd.arg("-copyts");
    }
    cmd.arg("-i").arg(path).args(["-map", "0:v:0"]);
    if with_audio {
        cmd.args(["-map", "0:a:0?"]);
    }
    cmd.args(["-c", "copy", "-f", "framehash", "-hash", "sha256", "-"]);
    let mut info = MediaInfo::default();
    let mut timing = crate::timing::PacketTiming::default();
    let mut pixel_aspect = 1.0;
    let mut streams = std::collections::HashMap::<usize, StreamTiming>::new();
    let (mut first, mut end, mut frames) = (f64::INFINITY, f64::NEG_INFINITY, 0u64);
    let mut times = Vec::new();
    let mut read_line = |line: &str| {
        if let Some(value) = line.strip_prefix("#dimensions 0: ") {
            let (w, h) = value.split_once('x').ok_or("Invalid dimensions")?;
            info.width = w.parse()?;
            info.height = h.parse()?;
        }
        if let Some(value) = line.strip_prefix("#codec_id 0: ") {
            info.codec = value.to_owned();
        }
        if let Some(value) = line.strip_prefix("#sar 0: ") {
            let (a, b) = value.split_once('/').ok_or("Invalid pixel aspect ratio")?;
            let (a, b) = (a.parse::<u32>()?, b.parse::<u32>()?);
            // 0/1 means unspecified; FFmpeg treats these as square pixels.
            if a > 0 && b > 0 {
                pixel_aspect = f64::from(a) / f64::from(b);
            }
        }
        if line.starts_with("#extradata 0,")
            || line.starts_with("#codec_id 0:")
            || line.starts_with("#dimensions 0:")
            || line.starts_with("#sar 0:")
            || line.starts_with("#tb 0:")
        {
            if info.signature.len() + line.len() > 8192 {
                return Err("Video metadata exceeds its size limit".into());
            }
            info.signature.push_str(line);
            info.signature.push('\n');
        }
        if line.starts_with('#') || line.trim().is_empty() {
            if let Some((index, key, value)) = header_field(line) {
                let stream = streams.entry(index).or_default();
                match key {
                    "tb" => {
                        let (time_base, timescale) = parse_time_base(value)?;
                        stream.time_base = Some(time_base);
                        if index == 0 {
                            info.timescale = timescale.unwrap_or_default();
                        }
                    }
                    "media_type" => stream.media_type = Some(value.to_owned()),
                    "codec_id" => stream.codec = Some(value.to_owned()),
                    _ => {}
                }
            }
            return Ok(());
        }
        let (index, packet) = framehash_packet(line)?;
        let stream = streams.entry(index).or_default();
        match stream.media_type.as_deref() {
            Some("video") => {
                info.reordered |= packet.dts != packet.pts;
                timing.push(packet.pts, packet.duration);
                first = first.min(packet.pts as f64);
                end = end.max(packet.end as f64);
                frames += 1;
                times.push(packet.pts);
            }
            Some("audio") => {}
            _ => return Err("Framehash packet has no known media type".into()),
        }
        stream.push(packet);
        Ok(())
    };
    let (status, log) = if let Some((cancel, deadline)) = interrupt {
        crate::process::stream_interruptible(cmd, deadline, cancel, &mut read_line)?
    } else {
        crate::process::stream(
            cmd,
            Some(std::time::Duration::from_secs(120)),
            false,
            &mut read_line,
        )?
    };
    if !status.success() {
        let mut error = crate::engine::EngineError::new(
            "error.video",
            "inspect_video",
            Some(path),
            format!("Cannot inspect {}", path.display()),
        );
        error.technical = crate::engine::bounded(&log, 8192).into();
        return Err(Box::new(error));
    }
    let video = streams
        .get(&0)
        .filter(|stream| stream.media_type.as_deref() == Some("video"))
        .ok_or_else(|| {
            crate::engine::EngineError::new(
                "error.video",
                "inspect_video",
                Some(path),
                "No video packets were inspected.",
            )
        })?;
    let video_time_base = video.time_base.ok_or("Missing video time base")?;
    info.seconds = (end - first) * video_time_base;
    info.fixed = timing.regular();
    info.step = timing.step;
    info.decode_delay = timing.decode_delay;
    info.fps = frames as f64 / info.seconds;
    info.audio = log.contains("Audio:");
    info.frames = frames as usize;
    info.description = log
        .lines()
        .find(|l| l.contains("Video:"))
        .unwrap_or("")
        .into();
    info.display_width = f64::from(info.width) * pixel_aspect;
    info.display_height = f64::from(info.height);
    info.square_pixels = (pixel_aspect - 1.0).abs() < 1e-9;
    let rotation = display_rotation(&log);
    // FFmpeg autorotates decoded frames. Match the canvas to portrait sources.
    if (rotation.rem_euclid(180.0) - 90.0).abs() < 0.01 {
        std::mem::swap(&mut info.display_width, &mut info.display_height);
    }
    info.signature
        .push_str(&format!("#display_rotation: {rotation}\n"));
    info.rotation = rotation;
    if !info.seconds.is_finite() || info.seconds <= 0.0 || info.width == 0 || info.height == 0 {
        return Err("Invalid video duration or dimensions".into());
    }
    let video_start = video.first as f64 * video_time_base;
    let video_end = video.end as f64 * video_time_base;
    let first_audio = streams
        .values()
        .find(|stream| stream.media_type.as_deref() == Some("audio") && stream.packets > 0);
    let audio_start =
        first_audio.map(|stream| stream.first as f64 * stream.time_base.unwrap_or(0.0));
    let audio_end = first_audio.map(|stream| stream.end as f64 * stream.time_base.unwrap_or(0.0));
    let audio_codec = streams
        .values()
        .find(|stream| stream.media_type.as_deref() == Some("audio"))
        .and_then(|stream| stream.codec.clone());
    let duration = audio_end.map_or(video_end, |audio| video_end.max(audio));
    let unknown_final_duration = video.last_duration <= 0;
    if !video_start.is_finite()
        || !video_end.is_finite()
        || audio_start.is_some_and(|value| !value.is_finite())
        || audio_end.is_some_and(|value| !value.is_finite())
        || !duration.is_finite()
    {
        return Err("Invalid media presentation timestamps".into());
    }
    let peak_fps = peak_rate(times, video_time_base, info.fps);
    Ok(TimedMediaInfo {
        video: info,
        peak_fps,
        video_start,
        video_end,
        audio_start,
        audio_end,
        audio_codec,
        audio_streams: header_audio_streams(&log),
        duration,
        unknown_final_duration,
    })
}

#[cfg(test)]
mod timed_tests {
    use super::*;

    #[test]
    fn the_peak_rate_is_the_fastest_part_and_ignores_rounded_timestamps() {
        // 60 fps for one second, then 10 fps, in decode order.
        let mut times: Vec<i64> = (0..60).map(|i| i * 200).collect();
        times.extend((0..90).map(|i| 12_000 + i * 1_200));
        times.swap(3, 5);
        let peak = peak_rate(times, 1.0 / 12_000.0, 15.0);
        assert!((peak - 60.0).abs() < 1e-6, "{peak}");
        // A constant 30000/1001 rounded to the millisecond stays the average.
        let average = 30_000.0 / 1_001.0;
        let rounded = (0..300)
            .map(|i| (f64::from(i) * 1_000.0 / average).round() as i64)
            .collect();
        assert_eq!(peak_rate(rounded, 0.001, average), average);
        // Too short to measure, or equal times: the average.
        assert_eq!(peak_rate(vec![0, 1], 0.001, 25.0), 25.0);
        assert_eq!(peak_rate(vec![0; 9], 0.001, 25.0), 25.0);
        assert_eq!(peak_rate(Vec::new(), 0.001, 25.0), 25.0);
    }

    #[test]
    fn framehash_bounds_preserve_signed_demux_origin_and_unknown_final_duration() {
        let (video_tb, _) = parse_time_base("1/1000").unwrap();
        let (audio_tb, _) = parse_time_base("1/48000").unwrap();
        let mut video = StreamTiming {
            time_base: Some(video_tb),
            media_type: Some("video".into()),
            ..Default::default()
        };
        for row in [
            "0, -140, -100, 40, 1024, abc",
            "0, -100, -60, 40, 1024, def",
            "0, -20, 20, 0, 1024, ghi",
        ] {
            video.push(framehash_packet(row).unwrap().1);
        }
        let mut audio = StreamTiming {
            time_base: Some(audio_tb),
            media_type: Some("audio".into()),
            ..Default::default()
        };
        audio.push(framehash_packet("1, 0, 4800, 4800, 256, jkl").unwrap().1);
        audio.push(framehash_packet("1, 4800, 9600, 4800, 256, mno").unwrap().1);

        let video_start = video.first as f64 * video.time_base.unwrap();
        let video_end = video.end as f64 * video.time_base.unwrap();
        let audio_start = audio.first as f64 * audio.time_base.unwrap();
        let audio_end = audio.end as f64 * audio.time_base.unwrap();
        assert_eq!((video_start, video_end), (-0.1, 0.02));
        assert!((audio_start - 0.1).abs() < 1e-12);
        assert!((audio_end - 0.3).abs() < 1e-12);
        assert_eq!(video_end.max(audio_end), 0.3);
        assert!(video.last_duration <= 0);
    }

    #[test]
    fn framehash_audio_is_optional_and_input_header_counts_only_source_streams() {
        assert_eq!(
            header_field("#media_type 1: audio"),
            Some((1, "media_type", "audio"))
        );
        assert_eq!(parse_time_base("1/1000").unwrap(), (0.001, Some(1000)));
        assert!(parse_time_base("1/0").is_err());
        let log = "Input #0, matroska, from 'source.mkv':\n  Stream #0:0: Video: h264\n  Stream #0:1: Audio: aac\n  Stream #0:2: Audio: ac3\nOutput #0, framehash, to 'pipe:':\n  Stream #0:1: Audio: aac\n";
        assert_eq!(header_audio_streams(log), 2);
        let no_audio = StreamTiming::default();
        assert_eq!(no_audio.packets, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_duration_requires_three_finite_nonnegative_components() {
        assert_eq!(parse_time("01:02:03.44"), Some(3723.44));
        assert_eq!(parse_time("100:00:00.00"), Some(360000.0));
        assert_eq!(parse_time("00:00:00.00"), Some(0.0));
        for text in [
            "N/A",
            "00:01",
            "00:00:01:02",
            "00:00:NaN",
            "inf:00:00",
            "1e308:00:00",
            "00:-1:00",
            "00:00:-1",
        ] {
            assert_eq!(parse_time(text), None, "{text}");
        }
    }

    #[test]
    fn the_quick_log_gives_the_first_video_size_and_pixel_aspect() {
        let log = "Input #0, mov,mp4,m4a,3gp,3g2,mj2, from 'a.mp4':\n  Duration: 00:00:02.00, start: 0.000000, bitrate: 3214 kb/s\n  Stream #0:0[0x1](und): Video: h264 (High) (avc1 / 0x31637661), yuv420p(tv, bt709, progressive), 1920x1080 [SAR 1:1 DAR 16:9], 3200 kb/s, 25 fps, 25 tbr, 12800 tbn (default)\n  Stream #0:1[0x2](und): Audio: aac (LC) (mp4a / 0x6134706D), 48000 Hz, stereo, fltp, 320 kb/s (default)\n";
        assert_eq!(log_geometry(log), Some((1920, 1080, 1.0)));
        let pal = "  Stream #0:0: Video: mpeg2video (Main), yuv420p(tv, top first), 720x576 [SAR 16:15 DAR 4:3], 25 fps\n";
        assert_eq!(log_geometry(pal), Some((720, 576, 16.0 / 15.0)));
        // No SAR, or an unspecified one: square pixels.
        assert_eq!(
            log_geometry("  Stream #0:0: Video: vp9, yuv420p(tv), 640x360, 30 fps\n"),
            Some((640, 360, 1.0))
        );
        assert_eq!(
            log_geometry(
                "  Stream #0:0: Video: rawvideo, rgb24, 64x36 [SAR 0:1 DAR 0:1], 25 fps\n"
            ),
            Some((64, 36, 1.0))
        );
        assert_eq!(log_geometry("  Stream #0:0: Audio: aac, 48000 Hz\n"), None);
        assert_eq!(
            display_rotation("    displaymatrix: rotation of -90.00 degrees\n"),
            -90.0
        );
        assert_eq!(display_rotation(log), 0.0);
    }

    #[test]
    fn packet_timestamps_allow_negative_decode_times_but_reject_overflow() {
        let packet = packet_times("0, -80, 0, 40, 1024, abcdef").unwrap();
        assert_eq!(
            (packet.dts, packet.pts, packet.duration, packet.end),
            (-80, 0, 40, 40)
        );
        for row in [
            format!("0, 0, {}, 1", i64::MAX),
            format!("0, 0, {}, -1", i64::MIN),
            "0, 0, N/A, 40".into(),
            "0, 0, 0".into(),
            "".into(),
        ] {
            assert!(packet_times(&row).is_err(), "{row}");
        }
        assert_eq!(
            packet_times(&format!("0, 0, {}, 1", i64::MAX - 1))
                .unwrap()
                .end,
            i64::MAX
        );
    }
}
