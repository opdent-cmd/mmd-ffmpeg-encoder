//! ffmpeg child process + Annex B packet splitting.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::io::{Read, Write};
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use crate::config::Config;
use crate::mediatype::mmio_fourcc;
use crate::state::FormatInfo;

#[derive(Clone, Copy, PartialEq)]
pub enum CodecKind {
    H264,
    H265,
    Other,
}

#[derive(Clone, Copy, PartialEq)]
pub enum AlphaMode {
    WebmVp9,
    WebmAv1,
    MovProres,
    MkvFfv1,
}

pub fn alpha_mode_of(alpha_format: &str) -> Option<AlphaMode> {
    match alpha_format.to_ascii_lowercase().as_str() {
        "webm_vp9" | "vp9" => Some(AlphaMode::WebmVp9),
        "webm_av1" | "av1" => Some(AlphaMode::WebmAv1),
        "mov_prores" | "prores" => Some(AlphaMode::MovProres),
        "mkv_ffv1" | "ffv1" => Some(AlphaMode::MkvFfv1),
        _ => None,
    }
}

pub fn alpha_mode(cfg: &Config) -> Option<AlphaMode> {
    alpha_mode_of(&cfg.alpha_format)
}

pub fn pick_fourcc_mux(codec: &str, alpha_format: &str) -> (u32, &'static str) {
    // Transparent output always uses an H.264 elementary stream on the
    // DirectShow/AVI side (the temporary AVI is deleted after rendering);
    // the real transparent file is written in parallel by the same ffmpeg.
    if alpha_mode_of(alpha_format).is_some() {
        return (mmio_fourcc(b'H', b'2', b'6', b'4'), "h264");
    }
    if codec.contains("264") || codec.contains("h264") || codec.contains("avc") {
        (mmio_fourcc(b'H', b'2', b'6', b'4'), "h264")
    } else if codec.contains("265") || codec.contains("hevc") || codec.contains("h265") {
        (mmio_fourcc(b'H', b'E', b'V', b'C'), "hevc")
    } else if codec.contains("av1") {
        (mmio_fourcc(b'a', b'v', b'0', b'1'), "av1")
    } else if codec.contains("ffv1") {
        (mmio_fourcc(b'F', b'F', b'V', b'1'), "ffv1")
    } else if codec.contains("utvideo") {
        (mmio_fourcc(b'U', b'L', b'R', b'G'), "utvideo")
    } else {
        (mmio_fourcc(b'H', b'2', b'6', b'4'), "h264")
    }
}

/// Quick check that the configured encoder can actually be opened by this
/// ffmpeg build + driver. NVENC fails fast on a mismatched driver; ffmpeg
/// itself would otherwise only fail after the first frame arrives, which
/// would hang our write side.
pub fn codec_supported(cfg: &Config) -> bool {
    probe_codec(cfg)
}

fn probe_codec(cfg: &Config) -> bool {
    let mut args: Vec<String> = vec!["-hide_banner".into(), "-loglevel".into(), "warning".into()];
    if cfg.codec.contains("qsv") && alpha_mode(cfg).is_none() {
        args.push("-init_hw_device".into());
        args.push("qsv=hw".into());
        args.push("-filter_hw_device".into());
        args.push("hw".into());
    }
    args.extend([
        "-f".into(),
        "lavfi".into(),
        "-i".into(),
        "color=black:s=160x120:r=30:d=1".into(),
        "-frames:v".into(),
        "1".into(),
        "-map".into(),
        "0:v".into(),
    ]);
    if let Some(mode) = alpha_mode(cfg) {
        alpha_output_args(mode, cfg, &mut args);
    } else {
        let probe_fmt = FormatInfo {
            width: 160,
            height: 120,
            bpp: 24,
            bottom_up: false,
            pix_fmt: "bgr24".to_string(),
            frame_dur: 333_333,
        };
        let mut codec_args: Vec<String> = Vec::new();
        build_codec_args(cfg, &probe_fmt, &mut codec_args);
        args.extend(codec_args);
    }
    args.push("-f".into());
    args.push("null".into());
    args.push("-".into());
    run_probe(&cfg.ffmpeg_path, &args, &cfg.codec)
}

/// Spawn ffmpeg for a probe and wait up to 20 s. Some broken GPU drivers
/// can hang ffmpeg forever; never block MMD on that.
fn run_probe(ffmpeg_path: &str, args: &[String], label: &str) -> bool {
    let mut cmd = Command::new(ffmpeg_path);
    cmd.args(args)
        .creation_flags(0x08000000) // CREATE_NO_WINDOW
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            crate::state::debug_log(&format!("codec probe spawn failed ({}): {}", label, e));
            return false;
        }
    };
    let stderr = match child.stderr.take() {
        Some(s) => s,
        None => return false,
    };
    let err_text: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let et2 = err_text.clone();
    std::thread::spawn(move || {
        let mut r = stderr;
        let mut buf = [0u8; 4096];
        loop {
            match r.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    et2.lock()
                        .unwrap()
                        .push_str(&String::from_utf8_lossy(&buf[..n]));
                }
            }
        }
    });

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let _ = child.wait();
                let text = err_text.lock().unwrap().clone();
                // Some encoders silently fall back to a non-alpha pixel
                // format when they do not support yuva* (e.g. libaom-av1).
                // Treat that as unsupported so we fall back to an opaque
                // CPU container instead of writing a "transparent" file
                // without alpha.
                let alpha_dropped = text.contains("Incompatible pixel format")
                    || text.contains("auto-selecting format");
                if !status.success() || alpha_dropped {
                    crate::state::debug_log(&format!(
                        "codec probe {} failed (alpha_dropped={}): {}",
                        label,
                        alpha_dropped,
                        text.trim()
                    ));
                    return false;
                }
                return true;
            }
            Ok(None) => {}
            Err(_) => return false,
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            crate::state::debug_log(&format!("codec probe {} timed out after 20s", label));
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Resolve "auto*" codec names (written by the config UI's "自动（推荐）"
/// option) to the first encoder this machine actually supports: NVENC ->
/// QSV -> AMF -> CPU.
pub fn resolve_codec(cfg: &Config) -> String {
    let base = cfg.codec.trim().to_ascii_lowercase();
    if !base.starts_with("auto") {
        return cfg.codec.clone();
    }
    let candidates: &[&str] = if base.contains("265") || base.contains("hevc") {
        &["hevc_nvenc", "hevc_qsv", "hevc_amf", "libx265"]
    } else if base.contains("av1") {
        &["av1_nvenc", "av1_qsv", "av1_amf", "libaom-av1"]
    } else {
        &["h264_nvenc", "h264_qsv", "h264_amf", "libx264"]
    };
    for c in candidates {
        let mut probe = cfg.clone();
        probe.codec = c.to_string();
        if probe_codec(&probe) {
            crate::state::debug_log(&format!("auto codec resolved to {}", c));
            return c.to_string();
        }
    }
    crate::state::debug_log("auto codec: no hardware encoder available, using CPU");
    candidates.last().unwrap().to_string()
}

/// Encoder-side options for the transparent (alpha-capable) final file.
/// These codecs are CPU-only in practice (libvpx/libaom/prores/ffv1), so no
/// hardware device setup is needed.
fn alpha_output_args(mode: AlphaMode, cfg: &Config, a: &mut Vec<String>) {
    // Chroma stays 4:4:4 for VP9 and FFV1: MMD frames are RGBA, and 4:2:0
    // chroma upsampling shifts colors on semi-transparent edges (GLOW,
    // particles, anti-aliased silhouettes). FFV1 goes to 10 bit so the
    // lossless container survives the RGB->YUV round trip without quantizing
    // the 8-bit source.
    let (codec, pix_fmt) = match mode {
        AlphaMode::WebmVp9 => ("libvpx-vp9", "yuva444p"),
        AlphaMode::WebmAv1 => ("libaom-av1", "yuva420p"),
        AlphaMode::MovProres => ("prores_ks", "yuva444p10le"),
        AlphaMode::MkvFfv1 => ("ffv1", "yuva444p10le"),
    };
    a.push("-c:v".into());
    a.push(codec.into());
    a.push("-pix_fmt".into());
    a.push(pix_fmt.into());
    match mode {
        AlphaMode::WebmVp9 => {
            // libvpx needs alternate reference frames disabled for alpha.
            a.push("-strict".into());
            a.push("experimental".into());
            a.push("-auto-alt-ref".into());
            a.push("0".into());
            if cfg.bitrate > 0 {
                a.push("-b:v".into());
                a.push(cfg.bitrate.to_string());
            } else {
                a.push("-crf".into());
                a.push(if cfg.crf > 0 { cfg.crf } else { 18 }.to_string());
            }
            a.push("-deadline".into());
            a.push("good".into());
            a.push("-cpu-used".into());
            a.push("2".into());
            a.push("-row-mt".into());
            a.push("1".into());
        }
        AlphaMode::WebmAv1 => {
            if cfg.bitrate > 0 {
                a.push("-b:v".into());
                a.push(cfg.bitrate.to_string());
            } else {
                a.push("-crf".into());
                a.push(if cfg.crf > 0 { cfg.crf } else { 30 }.to_string());
            }
            a.push("-cpu-used".into());
            a.push("6".into());
            a.push("-row-mt".into());
            a.push("1".into());
        }
        AlphaMode::MovProres => {
            a.push("-profile:v".into());
            a.push("4444".into());
            a.push("-alpha_bits".into());
            a.push("8".into());
            a.push("-vendor".into());
            a.push("apl0".into());
        }
        AlphaMode::MkvFfv1 => {
            a.push("-level".into());
            a.push("3".into());
        }
    }
    for arg in cfg.extra.split_whitespace() {
        a.push(arg.to_string());
    }
}

/// Build the encoder-side options (filters, codec, preset, quality). Shared
/// by the real pipeline and the startup probe so the probe sees exactly the
/// same arguments the encoder will get.
/// RGB -> YUV conversion plus the colour description that goes with it.
/// MMD hands us sRGB frames; ffmpeg's swscale default is BT.601 and the
/// encoded stream carried no colour description at all, so BT.709 consumers
/// (Premiere, Resolve, Windows, browsers) showed a hue shift on saturated
/// colours. 'scale' does the conversion, 'setparams' stamps the values onto
/// the frames so the encoder actually writes them into the bitstream.
const COLOR_FILTER: &str = "scale=out_color_matrix=bt709:out_range=tv,\
setparams=color_primaries=bt709:color_trc=bt709:colorspace=bt709:range=tv";

/// One -vf chain per output: a second -vf would replace the first and drop the
/// flip with it.
fn video_filter_chain(bottom_up: bool, lossless: bool, qsv: bool) -> String {
    let mut parts: Vec<&str> = Vec::new();
    if bottom_up {
        parts.push("vflip");
    }
    // Lossless codecs keep RGB: forcing a matrix here would introduce the
    // conversion the user avoided by choosing a lossless codec.
    if !lossless {
        parts.push(COLOR_FILTER);
    }
    if qsv {
        parts.push("format=nv12,hwupload=extra_hw_frames=64");
    }
    parts.join(",")
}

fn push_color_args(a: &mut Vec<String>) {
    for value in [
        "-colorspace",
        "bt709",
        "-color_primaries",
        "bt709",
        "-color_trc",
        "bt709",
        "-color_range",
        "tv",
    ] {
        a.push(value.into());
    }
}

fn build_codec_args(cfg: &Config, fmt: &FormatInfo, a: &mut Vec<String>) {
    let nvenc = cfg.codec.contains("nvenc");
    let qsv = cfg.codec.contains("qsv");
    let amf = cfg.codec.contains("amf");
    let gpu = nvenc || qsv || amf;
    let lossless = cfg.codec.contains("ffv1")
        || cfg.codec.contains("utvideo")
        || cfg.codec.contains("huffyuv")
        || cfg.codec.contains("ffvhuff");

    if fmt.bottom_up {
        a.push("-vf".into());
        a.push(video_filter_chain(true, lossless, qsv));
    } else if !lossless || qsv {
        a.push("-vf".into());
        a.push(video_filter_chain(false, lossless, qsv));
    }
    a.push("-c:v".into());
    a.push(cfg.codec.clone());
    if !cfg.preset.is_empty() && !(nvenc && cfg.preset == "veryfast") {
        if amf {
            a.push("-quality".into());
        } else {
            a.push("-preset".into());
        }
        a.push(cfg.preset.clone());
    }
    let have_bitrate = cfg.bitrate > 0;
    let cbr = cfg.rate_mode.eq_ignore_ascii_case("cbr") && have_bitrate;
    // One second of video for VBR. A two-second VBV lets a short MMD clip run
    // at maxrate for most of its length, which is what users measured as "the
    // bitrate is above the value I set". CBR keeps the wider buffer because
    // the HRD/filler path needs the headroom.
    let bufsize = if cbr {
        cfg.bitrate.saturating_mul(2)
    } else {
        cfg.bitrate
    };
    let maxrate = if cbr {
        cfg.bitrate
    } else {
        cfg.bitrate.saturating_add(cfg.bitrate / 2)
    };
    if gpu {
        if have_bitrate {
            if cbr {
                // NVENC and AMF expose an explicit CBR switch. QSV selects
                // bitrate control from b/min/max/bufsize and does not expose
                // rc_mode in older bundled FFmpeg builds.
                if nvenc || amf {
                    a.push("-rc".into());
                    a.push("cbr".into());
                }
            } else if nvenc {
                a.push("-rc".into());
                a.push("vbr".into());
            } else if amf {
                a.push("-rc".into());
                a.push("vbr_peak".into());
            }
            a.push("-b:v".into());
            a.push(cfg.bitrate.to_string());
            a.push("-maxrate".into());
            a.push(maxrate.to_string());
            a.push("-bufsize".into());
            a.push(bufsize.to_string());
            if cbr {
                a.push("-minrate".into());
                a.push(cfg.bitrate.to_string());
                if nvenc {
                    // Strict GOP keeps the controller stable. FFmpeg 7 needs
                    // the standalone '-cbr' flag; FFmpeg 8 removed it and only
                    // keeps '-cbr_padding'. Both are probed from the encoder
                    // help so one build drives either release line.
                    let flags = nvenc_cbr_flags(
                        nvenc_option_supported(cfg, "-cbr"),
                        nvenc_cbr_padding_supported(cfg),
                    );
                    for flag in flags {
                        a.push(flag.into());
                    }
                } else if amf {
                    // AMF exposes HRD and filler controls separately.
                    a.push("-enforce_hrd".into());
                    a.push("1".into());
                    a.push("-filler_data".into());
                    a.push("1".into());
                } else if qsv {
                    // QSV's low-delay BRC is the cross-version switch that
                    // prevents the bitrate controller from undershooting.
                    a.push("-low_delay_brc".into());
                    a.push("1".into());
                }
            }
        } else if nvenc {
            a.push("-qp".into());
            a.push("23".into());
        } else if qsv {
            a.push("-global_quality".into());
            a.push("23".into());
        } else {
            a.push("-qp_i".into());
            a.push("23".into());
            a.push("-qp_p".into());
            a.push("23".into());
        }
    } else if have_bitrate {
        a.push("-b:v".into());
        a.push(cfg.bitrate.to_string());
        a.push("-maxrate".into());
        a.push(maxrate.to_string());
        a.push("-bufsize".into());
        a.push(bufsize.to_string());
        if cbr {
            a.push("-minrate".into());
            a.push(cfg.bitrate.to_string());
            // libx264 exposes the generic nal-hrd switch. libx265 uses its
            // own x265-params syntax, so do not pass this H.264-only option
            // to HEVC encoders.
            if cfg.codec.contains("264") {
                // x264 needs filler NAL units to keep a flat scene at the
                // requested rate. The generic nal-hrd option alone only
                // constrains the VBV and permits undershoot.
                a.push("-x264-params".into());
                a.push("nal-hrd=cbr:filler=1".into());
            }
        }
        if !gpu && (cfg.codec.contains("265") || cfg.codec.contains("hevc")) {
            let kbps = cfg.bitrate / 1000;
            let max_kbps = maxrate / 1000;
            let buf_kbps = bufsize / 1000;
            a.push("-x265-params".into());
            if cbr {
                a.push(format!(
                    "bitrate={}:vbv-maxrate={}:vbv-bufsize={}:hrd=1:strict-cbr=1",
                    kbps, max_kbps, buf_kbps
                ));
            } else {
                a.push(format!(
                    "bitrate={}:vbv-maxrate={}:vbv-bufsize={}",
                    kbps, max_kbps, buf_kbps
                ));
            }
        }
    } else if cfg.crf > 0 {
        a.push("-crf".into());
        a.push(cfg.crf.to_string());
    }
    if !lossless && !qsv {
        // QSV's filter chain already outputs NV12; setting -pix_fmt here
        // would conflict with the hardware frames.
        a.push("-pix_fmt".into());
        a.push("yuv420p".into());
    }
    if !lossless {
        push_color_args(a);
    }
    if !lossless && !nvenc && (cfg.codec.contains("264") || cfg.codec.contains("265")) {
        a.push("-bf".into());
        a.push("0".into());
    }
    for arg in cfg.extra.split_whitespace() {
        a.push(arg.to_string());
    }
}

fn nvenc_cbr_padding_supported(cfg: &Config) -> bool {
    nvenc_option_supported(cfg, "-cbr_padding")
}

/// True when `ffmpeg -h encoder=<codec>` lists `option` as a standalone flag.
///
/// The encoder help is parsed by option name rather than by substring on
/// purpose: `-cbr_padding` contains `-cbr`, so a naive search reports the
/// legacy FFmpeg 7 flag on FFmpeg 9 builds that only have the new one.
fn nvenc_option_supported(cfg: &Config, option: &str) -> bool {
    static CACHE: std::sync::OnceLock<Mutex<HashMap<String, bool>>> = std::sync::OnceLock::new();
    let key = format!("{}|{}|{}", cfg.ffmpeg_path, cfg.codec, option);
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(value) = cache.lock().unwrap().get(&key).copied() {
        return value;
    }
    let encoder = cfg.codec.trim();
    let result = Command::new(&cfg.ffmpeg_path)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-h",
            &format!("encoder={}", encoder),
        ])
        .creation_flags(0x08000000)
        .output()
        .map(|o| {
            let mut text = String::from_utf8_lossy(&o.stdout).into_owned();
            text.push_str(&String::from_utf8_lossy(&o.stderr));
            o.status.success() && help_lists_option(&text, option)
        })
        .unwrap_or(false);
    cache.lock().unwrap().insert(key, result);
    crate::state::debug_log(&format!(
        "NVENC {} capability for {}: {}",
        option, encoder, result
    ));
    result
}

/// Matches a whole option name in `ffmpeg -h` output, so `-cbr` does not match
/// the `-cbr_padding` line.
fn help_lists_option(text: &str, option: &str) -> bool {
    text.lines().any(|line| {
        line.trim_start().strip_prefix(option).is_some_and(|rest| {
            rest.is_empty() || rest.starts_with(|c: char| c.is_whitespace())
        })
    })
}

/// NVENC CBR flags for a probed FFmpeg build. Split out from `build_args` so
/// both release lines are covered by deterministic tests.
fn nvenc_cbr_flags(legacy_cbr: bool, padding: bool) -> Vec<&'static str> {
    let mut flags = Vec::new();
    if legacy_cbr {
        flags.push("-cbr");
        flags.push("1");
    }
    flags.push("-strict_gop");
    flags.push("1");
    if padding {
        flags.push("-cbr_padding");
        flags.push("1");
    }
    flags
}

/// CPU fallback config for when a GPU encoder is unavailable.
pub fn cpu_fallback(cfg: &Config) -> Config {
    let mut c = cfg.clone();
    c.codec = if cfg.codec.contains("265") || cfg.codec.contains("hevc") {
        "libx265".to_string()
    } else if cfg.codec.contains("av1") {
        "libaom-av1".to_string()
    } else {
        "libx264".to_string()
    };
    c.preset = "veryfast".to_string();
    c
}

/// ffmpeg container format name for our ini value.
fn container_format(cfg_container: &str) -> &'static str {
    match cfg_container.to_ascii_lowercase().as_str() {
        "mp4" | "m4v" => "mp4",
        "mkv" | "matroska" => "matroska",
        "mov" => "mov",
        "webm" => "webm",
        "ts" | "mpegts" => "mpegts",
        _ => "mp4",
    }
}

/// Escape a path for ffmpeg's tee muxer URL syntax.
fn tee_escape(path: &str) -> String {
    let mut s = path.replace('\\', "/");
    s = s
        .replace('[', "\\[")
        .replace(']', "\\]")
        .replace('|', "\\|")
        .replace(':', "\\:");
    s
}

pub fn build_args(cfg: &Config, fmt: &FormatInfo) -> Vec<String> {
    let (_, mux) = pick_fourcc_mux(&cfg.codec, &cfg.alpha_format);
    let alpha = alpha_mode(cfg);
    let qsv = cfg.codec.contains("qsv") && alpha.is_none();
    let fps = 10_000_000.0 / fmt.frame_dur as f64;

    let mut a: Vec<String> = vec![
        "-y".into(),
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-nostdin".into(),
    ];
    if qsv {
        // Make sure QSV really uses the Intel media engine: initialize the
        // device explicitly and upload frames to it before encoding.
        a.push("-init_hw_device".into());
        a.push("qsv=hw".into());
        a.push("-filter_hw_device".into());
        a.push("hw".into());
    }
    a.extend([
        "-f".into(),
        "rawvideo".into(),
        "-pix_fmt".into(),
        fmt.pix_fmt.clone(),
        "-s".into(),
        format!("{}x{}", fmt.width, fmt.height),
        "-r".into(),
        format!("{}", fps),
        "-i".into(),
        "pipe:0".into(),
    ]);
    if let Some(mode) = alpha {
        // Transparent final file (WebM/MOV/MKV with alpha) ...
        a.push("-vf".into());
        a.push(video_filter_chain(fmt.bottom_up, false, false));
        a.push("-map".into());
        a.push("0:v".into());
        alpha_output_args(mode, cfg, &mut a);
        a.push(if cfg.container_path.is_empty() {
            "transparent.out".into()
        } else {
            cfg.container_path.clone()
        });
        // ... plus an H.264 elementary stream on stdout for the DirectShow
        // AVI Mux (the temporary AVI is deleted after rendering).
        a.push("-vf".into());
        a.push(video_filter_chain(fmt.bottom_up, false, false));
        a.push("-map".into());
        a.push("0:v".into());
        for arg in ["-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p"] {
            a.push(arg.into());
        }
        push_color_args(&mut a);
        a.push("-f".into());
        a.push("h264".into());
        a.push("pipe:1".into());
    } else {
        build_codec_args(cfg, fmt, &mut a);
        a.push("-map".into());
        a.push("0:v".into());
        if !cfg.container.is_empty() && !cfg.container_path.is_empty() {
            let fmt_name = container_format(&cfg.container);
            let direct = fmt_name == "matroska" || fmt_name == "mov" || fmt_name == "webm";
            if direct {
                // Some muxers (matroska/mov/webm) fail as tee slaves, so
                // write the container directly and produce the AVI-side
                // elementary stream as a second output.
                a.push(cfg.container_path.clone());
                a.push("-vf".into());
                a.push(video_filter_chain(fmt.bottom_up, false, false));
                a.push("-map".into());
                a.push("0:v".into());
                for arg in ["-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p"] {
                    a.push(arg.into());
                }
                push_color_args(&mut a);
                a.push("-f".into());
                a.push("h264".into());
                a.push("pipe:1".into());
            } else {
                // Dual output via tee: the encoded stream goes to the extra
                // container AND to our stdout as an elementary stream.
                let url = format!(
                    "[f={}:onfail=ignore]{}|[f={}]pipe\\:1",
                    fmt_name,
                    tee_escape(&cfg.container_path),
                    mux
                );
                a.push("-f".into());
                a.push("tee".into());
                a.push(url);
            }
        } else {
            a.push("-f".into());
            a.push(mux.to_string());
            a.push("pipe:1".into());
        }
    }
    a
}

pub struct Encoder {
    pub child: Child,
    pub stdin: Option<ChildStdin>,
    pub packets: Arc<Mutex<VecDeque<Vec<u8>>>>,
    pub reader: Option<JoinHandle<()>>,
    pub reader_done: Arc<AtomicBool>,
    pub err_buf: Arc<Mutex<String>>,
}

/// stderr messages that mean the encoder could not be opened (e.g. the
/// ffmpeg build is too new for the installed NVIDIA driver).
const FAIL_KEYWORDS: [&str; 7] = [
    "Driver does not support",
    "Could not open encoder",
    "Error while opening encoder",
    "Error opening output file",
    "Unknown encoder",
    "No NVENC capable",
    "Conversion failed!",
];

impl Encoder {
    pub fn start(cfg: &Config, fmt: &FormatInfo) -> std::io::Result<Self> {
        crate::state::always_log(&format!("Encoder::start args: {:?}", build_args(cfg, fmt)));
        let mut cmd = Command::new(&cfg.ffmpeg_path);
        cmd.args(build_args(cfg, fmt))
            .creation_flags(0x08000000) // CREATE_NO_WINDOW
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn()?;

        // Read stderr in the background: ffmpeg often does NOT exit when the
        // encoder fails to open (it keeps waiting on stdin), so we must watch
        // its error output to detect e.g. an NVENC/driver mismatch.
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| std::io::Error::other("no ffmpeg stderr"))?;
        let err_buf: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
        let eb2 = err_buf.clone();
        std::thread::spawn(move || {
            let mut r = stderr;
            let mut buf = [0u8; 4096];
            loop {
                match r.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        eb2.lock()
                            .unwrap()
                            .push_str(&String::from_utf8_lossy(&buf[..n]));
                    }
                }
            }
        });

        // Give ffmpeg a moment to initialize; fail fast on early exit or an
        // encoder-open error in stderr instead of hanging on the pipe.
        for _ in 0..100 {
            if let Some(status) = child.try_wait()? {
                let _ = child.kill();
                let _ = child.wait();
                let text = err_buf.lock().unwrap().clone();
                return Err(std::io::Error::other(format!(
                    "ffmpeg exited during startup (code {}){}",
                    status,
                    if text.is_empty() {
                        String::new()
                    } else {
                        format!(": {}", text.trim())
                    }
                )));
            }
            let text = err_buf.lock().unwrap().clone();
            if let Some(kw) = FAIL_KEYWORDS.iter().find(|k| text.contains(**k)) {
                let _ = child.kill();
                let _ = child.wait();
                return Err(std::io::Error::other(format!(
                    "ffmpeg encoder open failed (\"{}\"): {}",
                    kw,
                    text.trim()
                )));
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }

        let stdin = child.stdin.take();
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| std::io::Error::other("no ffmpeg stdout"))?;

        let packets: Arc<Mutex<VecDeque<Vec<u8>>>> = Arc::new(Mutex::new(VecDeque::new()));
        let (_, mux) = pick_fourcc_mux(&cfg.codec, &cfg.alpha_format);
        let kind = if mux == "h264" {
            CodecKind::H264
        } else if mux == "hevc" {
            CodecKind::H265
        } else {
            CodecKind::Other
        };
        let annexb = Arc::new(Mutex::new(AnnexB::new(kind)));
        let reader_done = Arc::new(AtomicBool::new(false));

        let p2 = packets.clone();
        let a2 = annexb.clone();
        let d2 = reader_done.clone();
        let reader = std::thread::spawn(move || {
            let mut reader = stdout;
            let mut buf = [0u8; 65536];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        let mut pk = p2.lock().unwrap();
                        a2.lock().unwrap().feed(&buf[..n], &mut pk);
                    }
                    Err(_) => break,
                }
            }
            let mut pk = p2.lock().unwrap();
            a2.lock().unwrap().finish(&mut pk);
            d2.store(true, Ordering::SeqCst);
        });

        Ok(Encoder {
            child,
            stdin,
            packets,
            reader: Some(reader),
            reader_done,
            err_buf,
        })
    }

    pub fn write_frame(&mut self, data: &[u8]) -> std::io::Result<()> {
        if self.failed() {
            let text = self.err_buf.lock().unwrap().clone();
            return Err(std::io::Error::other(format!(
                "ffmpeg encoder failed while running: {}",
                text.trim()
            )));
        }
        match self.stdin.as_mut() {
            Some(s) => s.write_all(data),
            None => Ok(()),
        }
    }

    /// True if ffmpeg has reported an encoder error or has already exited.
    pub fn failed(&mut self) -> bool {
        if let Ok(Some(_)) = self.child.try_wait() {
            return true;
        }
        let text = self.err_buf.lock().unwrap();
        FAIL_KEYWORDS.iter().any(|k| text.contains(k))
    }

    /// Close stdin so ffmpeg flushes and emits the final packets.
    pub fn flush(&mut self) {
        self.stdin.take();
    }

    pub fn wait_reader(&mut self, timeout_ms: u64) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);
        while !self.reader_done.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        if let Some(h) = self.reader.take() {
            let _ = h.join();
        }
    }

    pub fn stop(&mut self) {
        self.flush();
        let text = self.err_buf.lock().unwrap().clone();
        if !text.trim().is_empty() {
            crate::state::debug_log(&format!("Encoder::stop ffmpeg stderr: {}", text.trim()));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        self.wait_reader(2000);
    }

    pub fn drain(&self) -> Vec<Vec<u8>> {
        let mut pk = self.packets.lock().unwrap();
        pk.drain(..).collect()
    }
}

// ---------------------------------------------------------------------------
// Annex B (H.264/HEVC) access-unit splitting
// ---------------------------------------------------------------------------

pub struct AnnexB {
    buf: Vec<u8>,
    group: Vec<u8>,
    group_has_vcl: bool,
    kind: CodecKind,
}

impl AnnexB {
    pub fn new(kind: CodecKind) -> Self {
        AnnexB {
            buf: Vec::new(),
            group: Vec::new(),
            group_has_vcl: false,
            kind,
        }
    }

    pub fn feed(&mut self, data: &[u8], out: &mut VecDeque<Vec<u8>>) {
        self.buf.extend_from_slice(data);
        self.parse(out);
    }

    pub fn finish(&mut self, out: &mut VecDeque<Vec<u8>>) {
        self.parse(out);
        // The last NAL has no trailing start code; handle the tail at EOF.
        if let Some((pos, len)) = Self::find_start(&self.buf, 0) {
            let nal_start = pos + len;
            if nal_start < self.buf.len() {
                let mut tail = self.buf[nal_start..].to_vec();
                while tail.last() == Some(&0) {
                    tail.pop();
                }
                if !tail.is_empty() {
                    self.push_nal(&tail, out);
                }
            }
        }
        self.buf.clear();
        if !self.group.is_empty() {
            out.push_back(std::mem::take(&mut self.group));
            self.group_has_vcl = false;
        }
    }

    fn nal_is_vcl(&self, h: u8) -> bool {
        if h & 0x80 != 0 {
            return false;
        }
        match self.kind {
            CodecKind::H264 => {
                let t = h & 0x1F;
                (1..=5).contains(&t)
            }
            CodecKind::H265 => {
                let t = (h >> 1) & 0x3F;
                t <= 31
            }
            CodecKind::Other => true,
        }
    }

    fn find_start(buf: &[u8], from: usize) -> Option<(usize, usize)> {
        let mut i = from;
        while i + 2 < buf.len() {
            if buf[i] == 0 && buf[i + 1] == 0 {
                if buf[i + 2] == 1 {
                    if i > 0 && buf[i - 1] == 0 {
                        return Some((i - 1, 4));
                    }
                    return Some((i, 3));
                }
                if i + 3 < buf.len() && buf[i + 2] == 0 && buf[i + 3] == 1 {
                    return Some((i, 4));
                }
            }
            i += 1;
        }
        None
    }

    fn flush_group(&mut self, out: &mut VecDeque<Vec<u8>>) {
        if !self.group.is_empty() {
            out.push_back(std::mem::take(&mut self.group));
            self.group_has_vcl = false;
        }
    }

    fn push_nal(&mut self, nal: &[u8], out: &mut VecDeque<Vec<u8>>) {
        let vcl = self.nal_is_vcl(nal[0]);
        // Each NAL in an access unit must be separated by a start code.
        self.group.extend_from_slice(&[0, 0, 0, 1]);
        self.group.extend_from_slice(nal);
        if vcl {
            self.group_has_vcl = true;
            self.flush_group(out);
        } else {
            if self.group_has_vcl && !self.group.is_empty() {
                self.flush_group(out);
            }
        }
    }

    fn parse(&mut self, out: &mut VecDeque<Vec<u8>>) {
        let Some((first, mut code_len)) = Self::find_start(&self.buf, 0) else {
            return;
        };
        let mut nal_start = first + code_len;
        let mut keep_from = first; // keep the leading start code in the buffer
        let mut nal = Vec::new();

        while let Some((next, cl)) = Self::find_start(&self.buf, nal_start) {
            code_len = cl;
            if next > nal_start {
                let mut nal_end = next;
                while nal_end > nal_start && self.buf[nal_end - 1] == 0 {
                    nal_end -= 1;
                }
                if nal_end > nal_start {
                    nal.clear();
                    nal.extend_from_slice(&self.buf[nal_start..nal_end]);
                    self.push_nal(&nal, out);
                }
            }
            nal_start = next + code_len;
            keep_from = next;
        }

        // Keep everything from the last complete start code onwards, so a
        // partially received NAL or start code is preserved for the next feed.
        self.buf.drain(..keep_from);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sc4() -> Vec<u8> {
        vec![0, 0, 0, 1]
    }

    #[test]
    fn splits_access_units() {
        let mut ab = AnnexB::new(CodecKind::H264);
        let mut out = VecDeque::new();
        let mut stream = Vec::new();
        // SPS + PPS + IDR (VCL) => one packet
        stream.extend(sc4());
        stream.extend([0x67, 1, 2]); // SPS
        stream.extend(sc4());
        stream.extend([0x68, 3, 4]); // PPS
        stream.extend(sc4());
        stream.extend([0x65, 5, 6]); // IDR slice
                                     // Next frame: SEI + P slice
        stream.extend(sc4());
        stream.extend([0x06, 7]); // SEI
        stream.extend(sc4());
        stream.extend([0x41, 8, 9]); // P slice

        // Feed in two chunks to exercise buffering.
        let split = 11;
        ab.feed(&stream[..split], &mut out);
        assert_eq!(out.len(), 0, "no complete access unit yet");
        ab.feed(&stream[split..], &mut out);
        ab.finish(&mut out);
        assert_eq!(out.len(), 2, "two access units after finish");

        let first = &out[0];
        assert!(
            first.windows(2).any(|w| w == [0x67, 1]),
            "SPS in first packet"
        );
        assert!(
            first.windows(2).any(|w| w == [0x68, 3]),
            "PPS in first packet"
        );
        assert!(
            first.windows(2).any(|w| w == [0x65, 5]),
            "IDR in first packet"
        );
        assert!(
            out[1].windows(2).any(|w| w == [0x06, 7]),
            "SEI in second packet"
        );
        assert!(
            out[1].windows(2).any(|w| w == [0x41, 8]),
            "P slice in second packet"
        );
    }

    #[test]
    fn handles_four_byte_and_three_byte_codes() {
        let mut ab = AnnexB::new(CodecKind::H264);
        let mut out = VecDeque::new();
        let mut stream = Vec::new();
        stream.extend(sc4());
        stream.extend([0x65, 1]);
        stream.extend([0, 0, 1]);
        stream.extend([0x41, 2]);
        ab.feed(&stream, &mut out);
        ab.finish(&mut out);
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn ignores_empty_tail() {
        let mut ab = AnnexB::new(CodecKind::H264);
        let mut out = VecDeque::new();
        ab.feed(&[0, 0, 0], &mut out);
        ab.finish(&mut out);
        assert!(out.is_empty());
    }

    fn test_cfg() -> Config {
        Config {
            ffmpeg_path: "ffmpeg".to_string(),
            codec: "libx264".to_string(),
            preset: "veryfast".to_string(),
            crf: 18,
            bitrate: 0,
            rate_mode: "crf".to_string(),
            extra: String::new(),
            out_lsample: 0,
            out_cbextra: 0,
            out_bisizeimage: 0,
            out_bitrate: 0,
            out_fourcc: String::new(),
            out_rcsource_zero: false,
            debug: false,
            container: String::new(),
            container_path: String::new(),
            alpha_format: String::new(),
            delete_avi: true,
            merge_audio: true,
            write_avi_video: false,
        }
    }

    fn test_fmt() -> FormatInfo {
        FormatInfo {
            width: 320,
            height: 240,
            bpp: 24,
            bottom_up: false,
            pix_fmt: "bgr24".to_string(),
            frame_dur: 333_333,
        }
    }

    #[test]
    fn every_yuv_output_declares_bt709() {
        // The stream used to be BT.601 with no colour description, which is the
        // "slight colour difference" users saw in BT.709-consuming editors.
        for (codec, container) in [
            ("libx264", "mp4"),
            ("libx265", "mkv"),
            ("h264_nvenc", "mp4"),
        ] {
            let mut c = test_cfg();
            c.codec = codec.to_string();
            c.container = container.to_string();
            c.container_path = format!("C:/out.{}", container);
            let joined = build_args(&c, &test_fmt()).join(" ");
            assert!(
                joined.contains("out_color_matrix=bt709"),
                "{codec}/{container} must convert with BT.709: {joined}"
            );
            assert!(
                joined.contains("setparams=color_primaries=bt709")
                    && joined.contains("color_trc=bt709")
                    && joined.contains("colorspace=bt709")
                    && joined.contains("range=tv"),
                "{codec}/{container} must describe its colour: {joined}"
            );
            assert!(
                joined.contains("-color_range tv"),
                "{codec}/{container} must tag the codec context: {joined}"
            );
        }
    }

    #[test]
    fn lossless_keeps_rgb_and_the_flip() {
        // Forcing a YUV matrix on a lossless export would add the very
        // conversion the user avoided.
        let mut c = test_cfg();
        c.codec = "ffv1".to_string();
        c.container = "mkv".to_string();
        c.container_path = "C:/out.mkv".to_string();
        let fmt = FormatInfo {
            bottom_up: true,
            ..test_fmt()
        };
        let args = build_args(&c, &fmt);
        let joined = args.join(" ");
        // Only the first output (the lossless container) must stay RGB; the
        // second output is the H.264 AVI stream, which converts by definition.
        let cut = joined.find("C:/out.mkv").expect("container path in args");
        let lossless_part = &joined[..cut];
        assert!(
            !lossless_part.contains("out_color_matrix"),
            "lossless must not convert: {joined}"
        );
        assert!(
            lossless_part.contains("-vf vflip"),
            "lossless still needs the flip: {joined}"
        );
        let avi_part = &joined[cut..];
        assert!(
            avi_part.contains("out_color_matrix=bt709") && avi_part.contains("-color_range tv"),
            "the AVI-side stream still converts and is tagged: {joined}"
        );
    }

    #[test]
    fn mp4_selects_the_tee_muxer() {
        // Selecting MP4 must actually produce an MP4 in addition to the
        // MMD-side elementary stream.
        let mut c = test_cfg();
        c.container = "mp4".to_string();
        c.container_path = "C:/out.mp4".to_string();
        let joined = build_args(&c, &test_fmt()).join(" ");
        assert!(joined.contains("-f tee"), "mp4 needs tee: {joined}");
        assert!(joined.contains("[f=mp4"), "mp4 slave: {joined}");
        assert!(joined.contains("pipe\\:1"), "AVI slave: {joined}");
    }

    #[test]
    fn vbr_nvenc_uses_bounded_peak_rate() {
        let mut c = test_cfg();
        c.codec = "h264_nvenc".to_string();
        c.rate_mode = "vbr".to_string();
        c.bitrate = 8_000_000;
        c.container = "mp4".to_string();
        c.container_path = "C:/out.mp4".to_string();
        let args = build_args(&c, &test_fmt());
        let joined = args.join(" ");
        assert!(joined.contains("-b:v 8000000"), "args: {}", joined);
        assert!(joined.contains("-maxrate 12000000"), "args: {}", joined);
        assert!(joined.contains("-bufsize 8000000"), "args: {}", joined);
        assert!(joined.contains("-rc vbr"), "NVENC VBR mode: {}", joined);
        assert!(!joined.contains("-rc cbr"), "no CBR rc: {}", joined);
        assert!(!joined.contains("-cbr 1"), "VBR must not enable CBR: {}", joined);
        assert!(
            !joined.contains("-x264-params"),
            "no x264 params: {}",
            joined
        );
    }

    #[test]
    fn amf_vbr_uses_peak_constrained_mode() {
        let mut c = test_cfg();
        c.codec = "h264_amf".to_string();
        c.rate_mode = "vbr".to_string();
        c.bitrate = 8_000_000;
        let args = build_args(&c, &test_fmt()).join(" ");
        assert!(args.contains("-rc vbr_peak"), "AMF VBR mode: {}", args);
        assert!(args.contains("-maxrate 12000000"), "peak cap: {}", args);
        assert!(!args.contains("-low_delay_brc"), "no CBR flag: {}", args);
    }

    #[test]
    fn cbr_adds_rate_control_for_gpu_and_cpu() {
        let mut gpu = test_cfg();
        gpu.codec = "h264_nvenc".to_string();
        gpu.rate_mode = "cbr".to_string();
        gpu.bitrate = 8_000_000;
        let args = build_args(&gpu, &test_fmt()).join(" ");
        assert!(args.contains("-rc cbr"), "NVENC CBR: {}", args);
        assert!(args.contains("-strict_gop 1"), "NVENC strict GOP: {}", args);
        assert!(args.contains("-minrate 8000000"), "minrate: {}", args);
        assert!(args.contains("-maxrate 8000000"), "maxrate: {}", args);
        assert!(args.contains("-bufsize 16000000"), "bufsize: {}", args);

        let mut cpu = test_cfg();
        cpu.rate_mode = "cbr".to_string();
        cpu.bitrate = 8_000_000;
        let args = build_args(&cpu, &test_fmt()).join(" ");
        assert!(
            args.contains("-x264-params nal-hrd=cbr:filler=1"),
            "x264 CBR filler: {}",
            args
        );
        assert!(args.contains("-maxrate 8000000"), "CPU maxrate: {}", args);

        let mut qsv = test_cfg();
        qsv.codec = "h264_qsv".to_string();
        qsv.rate_mode = "cbr".to_string();
        qsv.bitrate = 8_000_000;
        let args = build_args(&qsv, &test_fmt()).join(" ");
        assert!(
            !args.contains("-rc_mode"),
            "QSV must stay compatible: {}",
            args
        );
        assert!(args.contains("-minrate 8000000"), "QSV minrate: {}", args);
        assert!(
            args.contains("-low_delay_brc 1"),
            "QSV strict BRC: {}",
            args
        );

        let mut amf = test_cfg();
        amf.codec = "h264_amf".to_string();
        amf.rate_mode = "cbr".to_string();
        amf.bitrate = 8_000_000;
        let args = build_args(&amf, &test_fmt()).join(" ");
        assert!(args.contains("-enforce_hrd 1"), "AMF HRD: {}", args);
        assert!(args.contains("-filler_data 1"), "AMF filler: {}", args);
    }

    #[test]
    fn x265_cbr_uses_supported_strict_rate_control_options() {
        let mut c = test_cfg();
        c.codec = "libx265".to_string();
        c.rate_mode = "cbr".to_string();
        c.bitrate = 8_000_000;
        let args = build_args(&c, &test_fmt()).join(" ");
        assert!(args.contains("-maxrate 8000000"), "CBR maxrate: {}", args);
        assert!(args.contains("hrd=1:strict-cbr=1"), "x265 CBR flags: {}", args);
        assert!(!args.contains("nal-hrd"), "avoid unsupported x265 option: {}", args);
    }

    #[test]
    fn crf_cpu_uses_quality() {
        let c = test_cfg();
        let args = build_args(&c, &test_fmt());
        let joined = args.join(" ");
        assert!(joined.contains("-crf 18"), "args: {}", joined);
        assert!(!joined.contains("-b:v"), "no bitrate: {}", joined);
    }

    #[test]
    fn alpha_vp9_has_two_outputs_and_alpha() {
        let mut c = test_cfg();
        c.alpha_format = "webm_vp9".to_string();
        c.container = "webm".to_string();
        c.container_path = "C:/out.webm".to_string();
        let args = build_args(&c, &test_fmt());
        let joined = args.join(" ");
        assert!(joined.contains("-c:v libvpx-vp9"), "args: {}", joined);
        // 4:4:4 keeps semi-transparent edges from picking up 4:2:0 chroma
        // upsampling shifts; libvpx needs alternate reference frames off and
        // the pixel format marked experimental.
        assert!(
            joined.contains("-pix_fmt yuva444p"),
            "alpha pix fmt: {}",
            joined
        );
        assert!(joined.contains("-auto-alt-ref 0"), "alpha: {}", joined);
        assert!(joined.contains("-strict experimental"), "alpha: {}", joined);
        assert!(joined.contains("C:/out.webm"), "container path: {}", joined);
        assert!(
            joined.contains("-f h264 pipe:1"),
            "avi-side stream: {}",
            joined
        );
    }

    #[test]
    fn alpha_prores_uses_4444_profile() {
        let mut c = test_cfg();
        c.alpha_format = "mov_prores".to_string();
        c.container = "mov".to_string();
        c.container_path = "C:/out.mov".to_string();
        let args = build_args(&c, &test_fmt());
        let joined = args.join(" ");
        assert!(joined.contains("-c:v prores_ks"), "args: {}", joined);
        assert!(
            joined.contains("-profile:v 4444"),
            "prores 4444: {}",
            joined
        );
        assert!(joined.contains("yuva444p10le"), "alpha: {}", joined);
        assert!(joined.contains("-alpha_bits 8"), "alpha bits: {}", joined);
    }

    #[test]
    fn alpha_ffv1_keeps_10_bit_alpha() {
        let mut c = test_cfg();
        c.alpha_format = "mkv_ffv1".to_string();
        c.container = "mkv".to_string();
        c.container_path = "C:/out.mkv".to_string();
        let args = build_args(&c, &test_fmt());
        let joined = args.join(" ");
        assert!(joined.contains("-c:v ffv1"), "args: {}", joined);
        assert!(joined.contains("yuva444p10le"), "alpha: {}", joined);
    }

    #[test]
    fn alpha_uses_h264_fourcc_for_avi_side() {
        let mut c = test_cfg();
        c.alpha_format = "webm_vp9".to_string();
        let (fourcc, mux) = pick_fourcc_mux(&c.codec, &c.alpha_format);
        assert_eq!(mux, "h264");
        assert_ne!(fourcc, 0);
    }

    #[test]
    fn nvenc_cbr_flags_cover_both_release_lines() {
        // FFmpeg 7: standalone -cbr, no padding option.
        assert_eq!(
            nvenc_cbr_flags(true, false),
            vec!["-cbr", "1", "-strict_gop", "1"]
        );
        // FFmpeg 8+: -cbr is gone, padding may be available.
        assert_eq!(
            nvenc_cbr_flags(false, true),
            vec!["-strict_gop", "1", "-cbr_padding", "1"]
        );
    }

    #[test]
    fn help_option_match_is_whole_name() {
        // FFmpeg 7 help lines.
        let ff7 = "  -cbr               <boolean>    E..V....... Use cbr encoding mode\n";
        assert!(help_lists_option(ff7, "-cbr"));
        assert!(!help_lists_option(ff7, "-cbr_padding"));

        // FFmpeg 9 only has the padding flag; '-cbr' must not match it.
        let ff9 = "  -cbr_padding       <boolean>    E..V....... Pad the bitstream\n";
        assert!(help_lists_option(ff9, "-cbr_padding"));
        assert!(!help_lists_option(ff9, "-cbr"));
    }

    #[test]
    fn cpu_fallback_maps_codec_family() {
        let mut c = test_cfg();
        c.codec = "hevc_nvenc".to_string();
        let f = cpu_fallback(&c);
        assert_eq!(f.codec, "libx265");
        c.codec = "av1_nvenc".to_string();
        let f = cpu_fallback(&c);
        assert_eq!(f.codec, "libaom-av1");
        c.codec = "h264_qsv".to_string();
        let f = cpu_fallback(&c);
        assert_eq!(f.codec, "libx264");
    }
}
