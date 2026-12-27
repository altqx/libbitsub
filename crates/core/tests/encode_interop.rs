#![cfg(feature = "encode")]

#[cfg(feature = "text")]
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
#[cfg(feature = "text")]
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(feature = "text")]
use libbitsub_core::dvb::DvbParser;
use libbitsub_core::encode::{
    DvbBitDepth, DvbEncodeOptions, DvbFraming, EncodeCue, EncodeRegion, encode_dvb,
};
#[cfg(feature = "text")]
use libbitsub_core::encode::{
    FadeSpec, MksCompression, MksEncodeOptions, MksTrackInput, PgsEncodeOptions, PgsFrameRate,
    VobSubEncodeOptions, cues_from_dvb, cues_from_pgs, cues_from_vobsub, encode_pgs, encode_vobsub,
    encode_vobsub_mks, encode_vobsub_mks_multi,
};
#[cfg(feature = "text")]
use libbitsub_core::pgs::PgsParser;
#[cfg(feature = "text")]
use libbitsub_core::text::{
    TextFormat, TextRenderOptions, TextSubtitleEngine, encode_text_to_dvb, encode_text_to_mks,
    encode_text_to_pgs, encode_text_to_vobsub, parse_ass,
};
#[cfg(feature = "text")]
use libbitsub_core::vobsub::VobSubParser;

#[cfg(feature = "text")]
static DISCOVERED_FONT: OnceLock<Option<Vec<u8>>> = OnceLock::new();
static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempFileGuard {
    paths: Vec<PathBuf>,
}

impl TempFileGuard {
    fn new() -> Self {
        Self { paths: Vec::new() }
    }

    fn path(&mut self, name: &str) -> PathBuf {
        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!(
            "libbitsub_interop_{}_{}_{}",
            std::process::id(),
            seq,
            name
        ));
        self.paths.push(p.clone());
        p
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        for p in &self.paths {
            let _ = std::fs::remove_file(p);
        }
    }
}

#[cfg(feature = "text")]
fn find_system_latin_font_bytes() -> Option<&'static [u8]> {
    DISCOVERED_FONT
        .get_or_init(|| {
            const CANDIDATES: &[&str] = &[
                "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
                "/usr/share/fonts/TTF/DejaVuSans.ttf",
                "/usr/share/fonts/dejavu/DejaVuSans.ttf",
                "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
                "/usr/share/fonts/liberation/LiberationSans-Regular.ttf",
                "/usr/share/fonts/Adwaita/AdwaitaSans-Regular.ttf",
                "/usr/share/fonts/noto/NotoSans-Regular.ttf",
                "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
                "/usr/share/fonts/truetype/freefont/FreeSans.ttf",
                "/usr/share/fonts/gnu-free/FreeSans.otf",
                "/System/Library/Fonts/Helvetica.ttc",
                "/Library/Fonts/Arial.ttf",
            ];
            for path in CANDIDATES {
                if let Ok(bytes) = std::fs::read(path) {
                    if !bytes.is_empty() {
                        return Some(bytes);
                    }
                }
            }
            fn walk_for_ttf(dir: &Path, depth: usize) -> Option<Vec<u8>> {
                if depth > 4 {
                    return None;
                }
                let entries = std::fs::read_dir(dir).ok()?;
                for entry in entries.flatten() {
                    let p = entry.path();
                    if p.is_dir() {
                        if let Some(found) = walk_for_ttf(&p, depth + 1) {
                            return Some(found);
                        }
                    } else if let Some(ext) = p.extension().and_then(|e| e.to_str()) {
                        if ext.eq_ignore_ascii_case("ttf") || ext.eq_ignore_ascii_case("otf") {
                            let fname = p
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or("")
                                .to_ascii_lowercase();
                            if fname.contains("emoji") || fname.contains("music") {
                                continue;
                            }
                            if let Ok(bytes) = std::fs::read(&p) {
                                if !bytes.is_empty() {
                                    return Some(bytes);
                                }
                            }
                        }
                    }
                }
                None
            }
            walk_for_ttf(Path::new("/usr/share/fonts"), 0)
        })
        .as_deref()
}

#[cfg(feature = "text")]
fn make_text_engine() -> TextSubtitleEngine {
    let mut engine = TextSubtitleEngine::new();
    if let Some(bytes) = find_system_latin_font_bytes() {
        let added = engine.add_font_data(bytes.to_vec());
        assert!(added > 0, "discovered system font failed to load");
    } else {
        #[cfg(feature = "system-fonts")]
        engine.load_system_fonts();
    }
    assert!(
        engine.font_count() > 0,
        "at least one system font is required for text rasterization interop tests"
    );
    engine
}

#[cfg(feature = "text")]
fn visible_pixel_count(rgba: &[u8]) -> usize {
    rgba.chunks_exact(4).filter(|px| px[3] > 0).count()
}

#[cfg(feature = "text")]
fn assert_close_ms(actual: f64, expected: f64, tol_ms: f64, label: &str) {
    assert!(
        (actual - expected).abs() <= tol_ms,
        "{label}: expected {expected:.1} ms (±{tol_ms:.1} ms), got {actual:.1} ms"
    );
}

#[cfg(feature = "text")]
#[derive(Debug, Clone)]
struct DecodedCueSummary {
    start_ms: f64,
    end_ms: f64,
    min_y: u16,
    visible_pixels: usize,
    has_yellow: bool,
}

#[cfg(feature = "text")]
fn has_yellow_pixel(rgba: &[u8]) -> bool {
    rgba.chunks_exact(4).any(|px| {
        px[3] > 100
            && px[0] > 140
            && px[1] > 140
            && px[0].saturating_sub(px[2]) > 40
            && px[1].saturating_sub(px[2]) > 40
    })
}

#[cfg(feature = "text")]
fn summarize_compositions<'a>(
    comps: impl IntoIterator<Item = (u16, &'a [u8])>,
    start_ms: f64,
    end_ms: f64,
) -> Option<DecodedCueSummary> {
    let mut vis = 0usize;
    let mut min_y = u16::MAX;
    let mut yellow = false;
    for (y, rgba) in comps {
        let v = visible_pixel_count(rgba);
        if v > 0 {
            vis += v;
            min_y = min_y.min(y);
            yellow |= has_yellow_pixel(rgba);
        }
    }
    (vis > 0).then_some(DecodedCueSummary {
        start_ms,
        end_ms,
        min_y,
        visible_pixels: vis,
        has_yellow: yellow,
    })
}

#[cfg(feature = "text")]
fn summarize_vobsub_parser(
    parser: &mut VobSubParser,
    label: &str,
) -> (u16, u16, Vec<DecodedCueSummary>) {
    parser.set_deband_enabled(false);
    let sw = parser.screen_width();
    let sh = parser.screen_height();
    let mut cues = Vec::new();
    for i in 0..parser.count() {
        let frame = parser.render_at_index(i).unwrap_or_else(|| {
            panic!(
                "{label} failed to render cue {i}: {}",
                parser.last_render_issue()
            )
        });
        let vis = visible_pixel_count(&frame.rgba);
        cues.push(DecodedCueSummary {
            start_ms: parser.get_cue_start_time(i),
            end_ms: parser.get_cue_end_time(i),
            min_y: frame.y,
            visible_pixels: vis,
            has_yellow: has_yellow_pixel(&frame.rgba),
        });
    }
    (sw, sh, cues)
}

#[cfg(feature = "text")]
fn decode_pgs_visible_cues(sup: &[u8]) -> (u16, u16, Vec<DecodedCueSummary>) {
    let mut parser = PgsParser::new();
    let total = parser.parse(sup);
    assert!(total > 0, "PgsParser parsed zero display sets");
    let sw = parser.screen_width();
    let sh = parser.screen_height();
    let mut cues = Vec::new();
    for i in 0..total {
        let Some(frame) = parser.render_at_index(i) else {
            continue;
        };
        if let Some(summary) = summarize_compositions(
            frame.compositions.iter().map(|c| (c.y, c.rgba.as_slice())),
            parser.get_cue_start_time(i),
            parser.get_cue_end_time(i),
        ) {
            cues.push(summary);
        }
    }
    (sw, sh, cues)
}

#[cfg(feature = "text")]
fn decode_vobsub_cues(idx: &str, sub: &[u8]) -> (u16, u16, Vec<DecodedCueSummary>) {
    let mut parser = VobSubParser::new();
    parser.load_from_data(idx, sub.to_vec());
    summarize_vobsub_parser(&mut parser, "VobSubParser")
}

#[cfg(feature = "text")]
fn decode_mks_cues(mks: &[u8]) -> (u16, u16, Vec<DecodedCueSummary>) {
    let mut parser = VobSubParser::new();
    parser
        .load_from_mks(mks)
        .expect("VobSubParser::load_from_mks failed");
    summarize_vobsub_parser(&mut parser, "MKS VobSubParser")
}

#[cfg(feature = "text")]
fn decode_dvb_visible_cues(dvb: &[u8]) -> (u16, u16, Vec<DecodedCueSummary>) {
    let mut parser = DvbParser::new();
    let total = parser.parse(dvb);
    assert!(total > 0, "DvbParser parsed zero display sets");
    let sw = parser.screen_width();
    let sh = parser.screen_height();
    let mut cues = Vec::new();
    for i in 0..total {
        let Some(frame) = parser.render_at_index(i) else {
            continue;
        };
        if let Some(summary) = summarize_compositions(
            frame.compositions.iter().map(|c| (c.y, c.rgba.as_slice())),
            parser.get_cue_start_time(i),
            parser.get_cue_end_time(i),
        ) {
            cues.push(summary);
        }
    }
    (sw, sh, cues)
}

#[cfg(feature = "text")]
fn inspect_pgs_segments(sup: &[u8]) -> (usize, usize, usize) {
    let mut pcs_count = 0usize;
    let mut palette_only_pcs = 0usize;
    let mut ods_count = 0usize;
    let mut off = 0usize;
    while off + 13 <= sup.len() {
        assert_eq!(
            &sup[off..off + 2],
            b"PG",
            "invalid PGS magic at offset {off}"
        );
        let seg_type = sup[off + 10];
        let seg_len = u16::from_be_bytes([sup[off + 11], sup[off + 12]]) as usize;
        let payload = &sup[off + 13..off + 13 + seg_len];
        match seg_type {
            0x16 => {
                pcs_count += 1;
                if payload.len() >= 9 && payload[8] == 0x80 {
                    palette_only_pcs += 1;
                }
            }
            0x15 => {
                ods_count += 1;
            }
            _ => {}
        }
        off += 13 + seg_len;
    }
    assert_eq!(off, sup.len(), "trailing unparsed bytes in PGS stream");
    (pcs_count, palette_only_pcs, ods_count)
}

fn tool_installed(cmd: &str, version_arg: &str) -> bool {
    Command::new(cmd)
        .arg(version_arg)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn wrap_dvb_pes_in_mpegts(pes_stream: &[u8], page_id: u16, is_hd: bool) -> Vec<u8> {
    fn crc32_mpeg2(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &b in data {
            crc ^= (b as u32) << 24;
            for _ in 0..8 {
                if (crc & 0x8000_0000) != 0 {
                    crc = (crc << 1) ^ 0x04C1_1DB7;
                } else {
                    crc <<= 1;
                }
            }
        }
        crc
    }

    fn push_psi(out: &mut Vec<u8>, pid: u16, section: &[u8]) {
        let crc = crc32_mpeg2(section);
        let mut pkt = [0xFFu8; 188];
        pkt[0] = 0x47;
        pkt[1] = 0x40 | ((pid >> 8) as u8 & 0x1F);
        pkt[2] = (pid & 0xFF) as u8;
        pkt[3] = 0x10;
        pkt[4] = 0x00;
        pkt[5..5 + section.len()].copy_from_slice(section);
        pkt[5 + section.len()..9 + section.len()].copy_from_slice(&crc.to_be_bytes());
        out.extend_from_slice(&pkt);
    }

    let mut ts = Vec::new();
    let pat = [
        0x00, 0xB0, 0x0D, 0x00, 0x01, 0xC1, 0x00, 0x00, 0x00, 0x01, 0xE1, 0x00,
    ];
    push_psi(&mut ts, 0x0000, &pat);

    let subtitling_type = if is_hd { 0x14u8 } else { 0x10u8 };
    let mut pmt = vec![
        0x02,
        0xB0,
        0x1C,
        0x00,
        0x01,
        0xC1,
        0x00,
        0x00,
        0xE1,
        0x01,
        0xF0,
        0x00,
        0x06,
        0xE1,
        0x01,
        0xF0,
        0x0A,
        0x59,
        0x08,
        b'e',
        b'n',
        b'g',
        subtitling_type,
    ];
    pmt.extend_from_slice(&page_id.to_be_bytes());
    pmt.extend_from_slice(&page_id.to_be_bytes());
    push_psi(&mut ts, 0x0100, &pmt);

    let mut cc = 0u8;
    let mut off = 0usize;
    while off + 6 <= pes_stream.len() {
        assert_eq!(&pes_stream[off..off + 4], &[0x00, 0x00, 0x01, 0xBD]);
        let pes_len = u16::from_be_bytes([pes_stream[off + 4], pes_stream[off + 5]]) as usize;
        let pes_pkt = &pes_stream[off..off + 6 + pes_len];
        off += 6 + pes_len;

        let mut p_off = 0usize;
        let mut first = true;
        while p_off < pes_pkt.len() {
            let mut pkt = [0xFFu8; 188];
            pkt[0] = 0x47;
            pkt[1] = (if first { 0x40 } else { 0x00 }) | 0x01;
            pkt[2] = 0x01;
            let rem = pes_pkt.len() - p_off;
            if rem >= 184 {
                pkt[3] = 0x10 | (cc & 0x0F);
                pkt[4..188].copy_from_slice(&pes_pkt[p_off..p_off + 184]);
                p_off += 184;
            } else {
                pkt[3] = 0x30 | (cc & 0x0F);
                let stuff = 184 - rem;
                if stuff == 1 {
                    pkt[4] = 0;
                    pkt[5..5 + rem].copy_from_slice(&pes_pkt[p_off..]);
                } else {
                    pkt[4] = (stuff - 1) as u8;
                    pkt[5] = 0x00;
                    pkt[4 + stuff..188].copy_from_slice(&pes_pkt[p_off..]);
                }
                p_off = pes_pkt.len();
            }
            ts.extend_from_slice(&pkt);
            cc = (cc + 1) & 0x0F;
            first = false;
        }
    }
    ts
}

#[test]
fn ffmpeg_mpeg_pes_verification_if_available() {
    if !tool_installed("ffmpeg", "-version") || !tool_installed("ffprobe", "-version") {
        return;
    }

    let w = 64u16;
    let h = 16u16;
    let palette = [
        [0, 0, 0, 0],
        [255, 255, 255, 255],
        [255, 0, 0, 255],
        [0, 0, 0, 255],
    ];
    let mut rgba = Vec::with_capacity(w as usize * h as usize * 4);
    for y in 0..h as usize {
        for x in 0..w as usize {
            let idx = (x / 3 + y * 2) % palette.len();
            rgba.extend_from_slice(&palette[idx]);
        }
    }
    let cue = EncodeCue::new(
        1_000,
        3_000,
        vec![EncodeRegion::from_rgba(100, 400, w, h, rgba)],
    );
    let mut guard = TempFileGuard::new();

    for (name, bit_depth, sw, sh) in [
        ("2bit_sd", DvbBitDepth::Bits2, 720u16, 576u16),
        ("4bit_hd", DvbBitDepth::Bits4, 1920u16, 1080u16),
        ("8bit_hd", DvbBitDepth::Bits8, 1920u16, 1080u16),
    ] {
        let pes = encode_dvb(
            std::slice::from_ref(&cue),
            DvbEncodeOptions {
                screen_width: sw,
                screen_height: sh,
                bit_depth,
                framing: DvbFraming::Pes,
                ..Default::default()
            },
        )
        .unwrap();

        let ts = wrap_dvb_pes_in_mpegts(&pes, 1, sw != 720 || sh != 576);
        let tmp_path = guard.path(&format!("dvb_{name}.ts"));
        std::fs::write(&tmp_path, &ts).expect("write temp ts");

        let probe = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_name:packet=pts_time",
                "-of",
                "default=noprint_wrappers=1",
            ])
            .arg(&tmp_path)
            .output()
            .expect("run ffprobe");
        assert!(
            probe.status.success(),
            "ffprobe failed for {name}: {}",
            String::from_utf8_lossy(&probe.stderr)
        );
        let stdout = String::from_utf8_lossy(&probe.stdout);
        assert!(
            stdout.contains("codec_name=dvb_subtitle"),
            "ffprobe did not detect dvb_subtitle for {name}: {stdout}"
        );
        assert!(
            stdout.contains("pts_time=1.000000") && stdout.contains("pts_time=3.000000"),
            "ffprobe missing expected PTS timestamps for {name}: {stdout}"
        );

        let decode = Command::new("ffmpeg")
            .args(["-v", "error", "-err_detect", "explode", "-i"])
            .arg(&tmp_path)
            .args([
                "-filter_complex",
                &format!("color=s={sw}x{sh}:d=4[bg];[bg][0:s:0]overlay"),
                "-frames:v",
                "25",
                "-f",
                "null",
                "-",
            ])
            .output()
            .expect("run ffmpeg");

        let stderr = String::from_utf8_lossy(&decode.stderr);
        assert!(
            decode.status.success() && stderr.trim().is_empty(),
            "ffmpeg dvbsub decode failed for {name}: status={:?}, stderr={stderr}",
            decode.status
        );
    }
}

#[cfg(feature = "text")]
#[test]
fn srt_end_to_end_all_formats() {
    let mut engine = make_text_engine();
    let srt = "\
1
00:00:01,000 --> 00:00:03,000
<b>Hello</b> <i>World</i>!
Second line of dialogue.

2
00:00:04,500 --> 00:00:06,500
{\\an8}<font color=\"#FFFF00\">Top aligned yellow title</font>

3
00:00:07,000 --> 00:00:09,250
Final cue with <u>underline</u>.
";

    let expected_times = [(1000.0, 3000.0), (4500.0, 6500.0), (7000.0, 9250.0)];

    let pgs_bytes = encode_text_to_pgs(
        &mut engine,
        srt,
        Some(TextFormat::Srt),
        &TextRenderOptions::default(),
        PgsEncodeOptions::new(1920, 1080),
    )
    .expect("SRT -> PGS failed");
    let (sw, sh, pgs_cues) = decode_pgs_visible_cues(&pgs_bytes);
    assert_eq!((sw, sh), (1920, 1080));
    assert_eq!(pgs_cues.len(), 3, "PGS cue count mismatch");
    for (i, &(exp_s, exp_e)) in expected_times.iter().enumerate() {
        assert_close_ms(pgs_cues[i].start_ms, exp_s, 2.0, "PGS SRT start");
        assert_close_ms(pgs_cues[i].end_ms, exp_e, 2.0, "PGS SRT end");
        assert!(
            pgs_cues[i].visible_pixels > 200,
            "PGS SRT cue {i} too sparse"
        );
    }
    assert!(
        pgs_cues[1].min_y < pgs_cues[0].min_y,
        "PGS {{\\an8}} top cue (y={}) should sit above bottom cue (y={})",
        pgs_cues[1].min_y,
        pgs_cues[0].min_y
    );
    assert!(
        pgs_cues[1].has_yellow,
        "PGS yellow <font> color not preserved"
    );

    let mut sd_render = TextRenderOptions::default();
    sd_render.default_style.font_size = 28.0;
    let vob = encode_text_to_vobsub(
        &mut engine,
        srt,
        Some(TextFormat::Srt),
        &sd_render,
        VobSubEncodeOptions::default(),
    )
    .expect("SRT -> VobSub failed");
    let (vsw, vsh, vob_cues) = decode_vobsub_cues(&vob.idx, &vob.sub);
    assert_eq!((vsw, vsh), (720, 480));
    assert_eq!(vob_cues.len(), 3, "VobSub cue count mismatch");
    for (i, &(exp_s, exp_e)) in expected_times.iter().enumerate() {
        assert_close_ms(vob_cues[i].start_ms, exp_s, 2.0, "VobSub SRT start");
        assert_close_ms(vob_cues[i].end_ms, exp_e, 30.0, "VobSub SRT end");
        assert!(vob_cues[i].visible_pixels > 100, "VobSub SRT cue {i} empty");
    }
    assert!(vob_cues[1].min_y < vob_cues[0].min_y);
    assert!(
        vob_cues[1].has_yellow,
        "VobSub yellow <font> color not preserved"
    );

    let mks_bytes = encode_text_to_mks(
        &mut engine,
        srt,
        Some(TextFormat::Srt),
        &sd_render,
        VobSubEncodeOptions::default(),
    )
    .expect("SRT -> MKS failed");
    let (msw, msh, mks_cues) = decode_mks_cues(&mks_bytes);
    assert_eq!((msw, msh), (720, 480));
    assert_eq!(mks_cues.len(), 3, "MKS cue count mismatch");
    for (i, &(exp_s, exp_e)) in expected_times.iter().enumerate() {
        assert_close_ms(mks_cues[i].start_ms, exp_s, 2.0, "MKS SRT start");
        assert_close_ms(mks_cues[i].end_ms, exp_e, 30.0, "MKS SRT end");
        assert!(mks_cues[i].visible_pixels > 100, "MKS SRT cue {i} empty");
    }

    for framing in [DvbFraming::Pes, DvbFraming::Dv] {
        let dvb_bytes = encode_text_to_dvb(
            &mut engine,
            srt,
            Some(TextFormat::Srt),
            &TextRenderOptions::default(),
            DvbEncodeOptions {
                screen_width: 1920,
                screen_height: 1080,
                bit_depth: DvbBitDepth::Bits8,
                framing,
                ..Default::default()
            },
        )
        .expect("SRT -> DVB failed");
        let (dsw, dsh, dvb_cues) = decode_dvb_visible_cues(&dvb_bytes);
        assert_eq!((dsw, dsh), (1920, 1080));
        assert_eq!(dvb_cues.len(), 3, "DVB ({framing:?}) cue count mismatch");
        for (i, &(exp_s, exp_e)) in expected_times.iter().enumerate() {
            assert_close_ms(dvb_cues[i].start_ms, exp_s, 2.0, "DVB SRT start");
            assert_close_ms(dvb_cues[i].end_ms, exp_e, 2.0, "DVB SRT end");
            assert!(dvb_cues[i].visible_pixels > 200, "DVB SRT cue {i} empty");
        }
        assert!(dvb_cues[1].min_y < dvb_cues[0].min_y);
        assert!(
            dvb_cues[1].has_yellow,
            "DVB yellow <font> color not preserved"
        );
    }
}

#[cfg(all(feature = "text", feature = "system-fonts"))]
#[test]
fn system_fonts_loader_renders_srt_to_pgs() {
    let mut engine = TextSubtitleEngine::new();
    engine.load_system_fonts();
    assert!(
        engine.font_count() > 0,
        "load_system_fonts() found zero fonts on this host"
    );
    let srt = "1\n00:00:00,500 --> 00:00:02,000\nLoaded via system-fonts!\n";
    let sup = encode_text_to_pgs(
        &mut engine,
        srt,
        None,
        &TextRenderOptions::default(),
        PgsEncodeOptions::new(1280, 720),
    )
    .expect("system-fonts SRT -> PGS failed");
    let (sw, sh, cues) = decode_pgs_visible_cues(&sup);
    assert_eq!((sw, sh), (1280, 720));
    assert_eq!(cues.len(), 1);
    assert!(cues[0].visible_pixels > 100);
}

#[cfg(feature = "text")]
#[test]
fn webvtt_cue_settings_color_class_and_progressive_reveal_all_formats() {
    let mut engine = make_text_engine();
    let vtt = "\
WEBVTT

NOTE Cue settings, color class, and intra-cue progressive reveal timestamps.

STYLE
::cue(.accent) {
  color: #00FFFF;
}

00:00:01.000 --> 00:00:03.000 align:center line:15% size:80% position:50%
<c.yellow>Yellow Banner</c> at top

00:00:04.000 --> 00:00:07.000 align:center line:85%
One <00:00:05.000>Two <00:00:06.000><c.accent>Three</c>
";

    let pgs = encode_text_to_pgs(
        &mut engine,
        vtt,
        Some(TextFormat::Vtt),
        &TextRenderOptions::default(),
        PgsEncodeOptions::new(1280, 720),
    )
    .expect("VTT -> PGS failed");
    let (sw, sh, pgs_cues) = decode_pgs_visible_cues(&pgs);
    assert_eq!((sw, sh), (1280, 720));
    assert_eq!(
        pgs_cues.len(),
        4,
        "VTT progressive reveal should yield 4 PGS cues"
    );
    assert_close_ms(pgs_cues[0].start_ms, 1000.0, 2.0, "VTT PGS cue0 start");
    assert_close_ms(pgs_cues[0].end_ms, 3000.0, 2.0, "VTT PGS cue0 end");
    assert!(
        pgs_cues[0].has_yellow,
        "VTT <c.yellow> color missing in PGS"
    );
    assert!(
        pgs_cues[0].min_y < pgs_cues[1].min_y,
        "VTT line:15% cue should be above line:85% cue"
    );
    assert_close_ms(pgs_cues[1].start_ms, 4000.0, 2.0, "VTT reveal 1 start");
    assert_close_ms(pgs_cues[2].start_ms, 5000.0, 2.0, "VTT reveal 2 start");
    assert_close_ms(pgs_cues[3].start_ms, 6000.0, 2.0, "VTT reveal 3 start");
    assert_close_ms(pgs_cues[3].end_ms, 7000.0, 2.0, "VTT reveal 3 end");
    assert!(
        pgs_cues[2].visible_pixels > pgs_cues[1].visible_pixels
            && pgs_cues[3].visible_pixels > pgs_cues[2].visible_pixels,
        "progressive reveal pixels should grow monotonically: {}, {}, {}",
        pgs_cues[1].visible_pixels,
        pgs_cues[2].visible_pixels,
        pgs_cues[3].visible_pixels
    );

    let mut sd_render = TextRenderOptions::default();
    sd_render.default_style.font_size = 28.0;
    let vob = encode_text_to_vobsub(
        &mut engine,
        vtt,
        Some(TextFormat::Vtt),
        &sd_render,
        VobSubEncodeOptions::default(),
    )
    .expect("VTT -> VobSub failed");
    let (_, _, vob_cues) = decode_vobsub_cues(&vob.idx, &vob.sub);
    assert_eq!(vob_cues.len(), 4, "VTT VobSub cue count mismatch");
    assert!(vob_cues[0].visible_pixels > 100);
    assert!(vob_cues[3].visible_pixels > vob_cues[1].visible_pixels);

    let mks = encode_text_to_mks(
        &mut engine,
        vtt,
        Some(TextFormat::Vtt),
        &sd_render,
        VobSubEncodeOptions::default(),
    )
    .expect("VTT -> MKS failed");
    let (_, _, mks_cues) = decode_mks_cues(&mks);
    assert_eq!(mks_cues.len(), 4, "VTT MKS cue count mismatch");
    assert!(mks_cues[3].visible_pixels > mks_cues[1].visible_pixels);

    let dvb = encode_text_to_dvb(
        &mut engine,
        vtt,
        Some(TextFormat::Vtt),
        &TextRenderOptions::default(),
        DvbEncodeOptions {
            screen_width: 1280,
            screen_height: 720,
            bit_depth: DvbBitDepth::Bits8,
            framing: DvbFraming::Pes,
            ..Default::default()
        },
    )
    .expect("VTT -> DVB failed");
    let (_, _, dvb_cues) = decode_dvb_visible_cues(&dvb);
    assert_eq!(dvb_cues.len(), 4, "VTT DVB cue count mismatch");
    assert!(dvb_cues[0].has_yellow);
    assert!(dvb_cues[3].visible_pixels > dvb_cues[1].visible_pixels);
}

#[cfg(feature = "text")]
#[test]
fn ass_vector_drawing_p1_works_without_any_font_across_all_formats() {
    let mut engine = TextSubtitleEngine::new();
    assert_eq!(engine.font_count(), 0);

    let ass = "\
[Script Info]
ScriptType: v4.00+
PlayResX: 1280
PlayResY: 720
ScaledBorderAndShadow: yes

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Draw,NonExistentFont,48,&H0000FFFF,&H00FFFFFF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,3,2,5,20,20,20,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:03.50,Draw,,0,0,0,,{\\an5\\pos(640,360)\\p1}m 0 0 l 160 0 l 160 80 l 0 80{\\p0}
";

    let pgs = encode_text_to_pgs(
        &mut engine,
        ass,
        Some(TextFormat::Ass),
        &TextRenderOptions::default(),
        PgsEncodeOptions::new(1280, 720),
    )
    .expect("fontless ASS \\p1 -> PGS failed");
    let (_, _, pgs_cues) = decode_pgs_visible_cues(&pgs);
    assert_eq!(pgs_cues.len(), 1);
    assert!(pgs_cues[0].visible_pixels > 5000);
    assert!(pgs_cues[0].has_yellow);

    let vob = encode_text_to_vobsub(
        &mut engine,
        ass,
        Some(TextFormat::Ass),
        &TextRenderOptions::default(),
        VobSubEncodeOptions::default(),
    )
    .expect("fontless ASS \\p1 -> VobSub failed");
    let (_, _, vob_cues) = decode_vobsub_cues(&vob.idx, &vob.sub);
    assert_eq!(vob_cues.len(), 1);
    assert!(vob_cues[0].visible_pixels > 2000);

    let mks = encode_text_to_mks(
        &mut engine,
        ass,
        Some(TextFormat::Ass),
        &TextRenderOptions::default(),
        VobSubEncodeOptions::default(),
    )
    .expect("fontless ASS \\p1 -> MKS failed");
    let (_, _, mks_cues) = decode_mks_cues(&mks);
    assert_eq!(mks_cues.len(), 1);
    assert!(mks_cues[0].visible_pixels > 2000);

    let dvb = encode_text_to_dvb(
        &mut engine,
        ass,
        Some(TextFormat::Ass),
        &TextRenderOptions::default(),
        DvbEncodeOptions {
            screen_width: 1280,
            screen_height: 720,
            ..Default::default()
        },
    )
    .expect("fontless ASS \\p1 -> DVB failed");
    let (_, _, dvb_cues) = decode_dvb_visible_cues(&dvb);
    assert_eq!(dvb_cues.len(), 1);
    assert!(dvb_cues[0].visible_pixels > 5000);
}

#[cfg(feature = "text")]
#[test]
fn ass_full_features_blur_rotations_clips_move_transform_karaoke_and_collisions() {
    let mut engine = make_text_engine();
    let ass = "\
[Script Info]
ScriptType: v4.00+
PlayResX: 1280
PlayResY: 720
ScaledBorderAndShadow: yes
WrapStyle: 0

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,44,&H00FFFFFF,&H0000FFFF,&H00000000,&H80000000,-1,0,0,0,100,100,0,0,1,3,2,2,40,40,30,1
Style: Boxed,Arial,40,&H00FFFFFF,&H0000FFFF,&H00202020,&H60000000,0,0,0,0,100,100,0,0,3,8,2,8,40,40,30,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:00.50,0:00:01.50,Boxed,,0,0,0,,{\\blur2\\be1\\frz10\\frx15}Rotated blurred opaque box
Dialogue: 0,0:00:01.50,0:00:02.50,Default,,0,0,0,,{\\clip(100,500,1180,710)}Rect clipped line
Dialogue: 0,0:00:02.50,0:00:03.50,Default,,0,0,0,,{\\iclip(1,m 0 0 l 40 0 l 40 40 l 0 40)}Vector iclip line
Dialogue: 0,0:00:03.50,0:00:04.50,Default,,0,0,0,,{\\move(400,600,800,600,0,1000)\\t(0,1000,\\c&H0000FF&)}Moving transform
Dialogue: 0,0:00:04.50,0:00:05.50,Default,,0,0,0,,{\\k40}Ka{\\kf60}raoke
Dialogue: 0,0:00:06.00,0:00:07.50,Default,,0,0,0,,Bottom line one (collision)
Dialogue: 0,0:00:06.00,0:00:07.50,Default,,0,0,0,,Bottom line two (stacked above)
";

    let render_opts = TextRenderOptions {
        animation_fps: Some(4.0),
        ..Default::default()
    };

    let pgs = encode_text_to_pgs(
        &mut engine,
        ass,
        Some(TextFormat::Ass),
        &render_opts,
        PgsEncodeOptions::new(1280, 720),
    )
    .expect("Full ASS -> PGS failed");
    let (sw, sh, pgs_cues) = decode_pgs_visible_cues(&pgs);
    assert_eq!((sw, sh), (1280, 720));
    assert!(
        pgs_cues.len() >= 10,
        "expected >=10 sampled/discrete PGS cues for animated ASS, got {}",
        pgs_cues.len()
    );
    let collision_cue = pgs_cues
        .iter()
        .find(|c| (c.start_ms - 6000.0).abs() <= 5.0)
        .expect("missing collision-avoidance cue at 6000 ms");
    assert!(collision_cue.visible_pixels > 500);

    let vob = encode_text_to_vobsub(
        &mut engine,
        ass,
        Some(TextFormat::Ass),
        &render_opts,
        VobSubEncodeOptions::default(),
    )
    .expect("Full ASS -> VobSub failed");
    let (_, _, vob_cues) = decode_vobsub_cues(&vob.idx, &vob.sub);
    assert!(
        vob_cues.len() >= 10,
        "expected >=10 VobSub cues for animated ASS"
    );
    assert!(vob_cues.iter().all(|c| c.visible_pixels > 0));

    let mks = encode_text_to_mks(
        &mut engine,
        ass,
        Some(TextFormat::Ass),
        &render_opts,
        VobSubEncodeOptions::default(),
    )
    .expect("Full ASS -> MKS failed");
    let (_, _, mks_cues) = decode_mks_cues(&mks);
    assert_eq!(mks_cues.len(), vob_cues.len());
    assert!(mks_cues.iter().all(|c| c.visible_pixels > 0));

    let dvb = encode_text_to_dvb(
        &mut engine,
        ass,
        Some(TextFormat::Ass),
        &render_opts,
        DvbEncodeOptions {
            screen_width: 1280,
            screen_height: 720,
            ..Default::default()
        },
    )
    .expect("Full ASS -> DVB failed");
    let (_, _, dvb_cues) = decode_dvb_visible_cues(&dvb);
    assert!(
        dvb_cues.len() >= 10,
        "expected >=10 DVB cues for animated ASS"
    );
    assert!(dvb_cues.iter().all(|c| c.visible_pixels > 0));
}

#[cfg(feature = "text")]
#[test]
fn ass_fad_uses_pgs_palette_only_optimization_vs_vobsub_and_dvb_sampled_frames() {
    let mut engine = make_text_engine();
    let ass = "\
[Script Info]
ScriptType: v4.00+
PlayResX: 1280
PlayResY: 720

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,48,&H00FFFFFF,&H00FFFFFF,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,2,1,2,20,20,30,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,{\\fad(400,400)}Smooth Fade Subtitle
";

    let doc = parse_ass(ass).expect("parse_ass");
    let opt_pgs = TextRenderOptions {
        screen_width: 1280,
        screen_height: 720,
        optimize_simple_fade: true,
        ..Default::default()
    };
    let fast_cues = engine
        .render_document(&doc, &opt_pgs)
        .expect("render_document");
    assert_eq!(
        fast_cues.len(),
        1,
        "optimize_simple_fade=true should emit 1 cue"
    );
    assert_eq!(
        fast_cues[0].fade,
        Some(FadeSpec {
            fade_in_ms: 400,
            fade_out_ms: 400
        })
    );

    let mut pgs_opts = PgsEncodeOptions::new(1280, 720);
    pgs_opts.palette_fade_fps = Some(10.0);
    let sup = encode_text_to_pgs(
        &mut engine,
        ass,
        Some(TextFormat::Ass),
        &TextRenderOptions::default(),
        pgs_opts,
    )
    .expect("ASS \\fad -> PGS failed");
    let (pcs_count, palette_only_pcs, ods_count) = inspect_pgs_segments(&sup);
    assert!(
        palette_only_pcs >= 4,
        "expected >=4 PGS palette-only fade updates (0x80), got {palette_only_pcs} (total PCS={pcs_count})"
    );
    assert_eq!(
        ods_count, 1,
        "PGS palette-only fade must NOT re-encode ODS bitmaps (got {ods_count} ODS)"
    );
    let (_, _, pgs_cues) = decode_pgs_visible_cues(&sup);
    assert!(!pgs_cues.is_empty());

    let fade_render = TextRenderOptions {
        animation_fps: Some(10.0),
        ..Default::default()
    };

    let vob = encode_text_to_vobsub(
        &mut engine,
        ass,
        Some(TextFormat::Ass),
        &fade_render,
        VobSubEncodeOptions::default(),
    )
    .expect("ASS \\fad -> VobSub failed");
    let (_, _, vob_cues) = decode_vobsub_cues(&vob.idx, &vob.sub);
    assert!(
        vob_cues.len() >= 5,
        "VobSub should sample multiple frames across \\fad(400,400), got {}",
        vob_cues.len()
    );

    let dvb = encode_text_to_dvb(
        &mut engine,
        ass,
        Some(TextFormat::Ass),
        &fade_render,
        DvbEncodeOptions {
            screen_width: 1280,
            screen_height: 720,
            ..Default::default()
        },
    )
    .expect("ASS \\fad -> DVB failed");
    let (_, _, dvb_cues) = decode_dvb_visible_cues(&dvb);
    assert!(
        dvb_cues.len() >= 5,
        "DVB-SUB should sample multiple frames across \\fad(400,400), got {}",
        dvb_cues.len()
    );
}

#[cfg(feature = "text")]
#[test]
fn transcode_real_testfile_vobsub_idx_sub_and_mks_to_pgs() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let testfiles = manifest_dir.join("src/testfiles");
    let idx_str =
        std::fs::read_to_string(testfiles.join("vobsub.idx")).expect("read testfiles/vobsub.idx");
    let sub_bytes = std::fs::read(testfiles.join("vobsub.sub")).expect("read testfiles/vobsub.sub");
    let mks_bytes = std::fs::read(testfiles.join("vobsub.mks")).expect("read testfiles/vobsub.mks");

    let mut vob_parser = VobSubParser::new();
    vob_parser.load_from_data(&idx_str, sub_bytes);
    vob_parser.set_deband_enabled(false);
    let (vsw, vsh, all_vob_cues) = cues_from_vobsub(&mut vob_parser);
    assert!(vsw > 0 && vsh > 0 && !all_vob_cues.is_empty());

    let sample_cues: Vec<EncodeCue> = all_vob_cues.into_iter().take(15).collect();
    let pgs_from_vob = encode_pgs(&sample_cues, PgsEncodeOptions::new(vsw, vsh))
        .expect("transcode vobsub.{idx,sub} -> PGS failed");
    let (psw, psh, pgs_cues) = decode_pgs_visible_cues(&pgs_from_vob);
    assert_eq!((psw, psh), (vsw, vsh));
    assert!(
        pgs_cues.len() >= sample_cues.len() - 1 && !pgs_cues.is_empty(),
        "expected ~{} transcoded PGS cues, got {}",
        sample_cues.len(),
        pgs_cues.len()
    );
    assert_close_ms(
        pgs_cues[0].start_ms,
        sample_cues[0].start_ms as f64,
        2.0,
        "vobsub->pgs first cue start",
    );
    assert!(pgs_cues.iter().all(|c| c.visible_pixels > 0));

    let mut mks_parser = VobSubParser::new();
    mks_parser
        .load_from_mks(&mks_bytes)
        .expect("load testfiles/vobsub.mks");
    mks_parser.set_deband_enabled(false);
    let (msw, msh, all_mks_cues) = cues_from_vobsub(&mut mks_parser);
    assert!(msw > 0 && msh > 0 && !all_mks_cues.is_empty());
    let sample_mks: Vec<EncodeCue> = all_mks_cues.into_iter().take(15).collect();
    let pgs_from_mks = encode_pgs(&sample_mks, PgsEncodeOptions::new(msw, msh))
        .expect("transcode vobsub.mks -> PGS failed");
    let (p2w, p2h, pgs_mks_cues) = decode_pgs_visible_cues(&pgs_from_mks);
    assert_eq!((p2w, p2h), (msw, msh));
    assert!(!pgs_mks_cues.is_empty());
    assert_close_ms(
        pgs_mks_cues[0].start_ms,
        sample_mks[0].start_ms as f64,
        2.0,
        "mks->pgs first cue start",
    );
}

#[cfg(feature = "text")]
#[test]
fn transcode_pgs_to_vobsub_mks_roundtrip() {
    let mut engine = make_text_engine();
    let srt = "\
1
00:00:01,000 --> 00:00:02,800
Transcode from PGS

2
00:00:03,500 --> 00:00:05,200
Into Matroska MKS
";

    let mut render_opts = TextRenderOptions::default();
    render_opts.default_style.font_size = 30.0;
    let pgs = encode_text_to_pgs(
        &mut engine,
        srt,
        Some(TextFormat::Srt),
        &render_opts,
        PgsEncodeOptions::new(720, 480),
    )
    .expect("SRT -> PGS");

    let mut pgs_parser = PgsParser::new();
    pgs_parser.parse(&pgs);
    let (sw, sh, cues) = cues_from_pgs(&mut pgs_parser);
    assert_eq!((sw, sh), (720, 480));
    assert_eq!(cues.len(), 2);

    let mks = encode_vobsub_mks(
        &cues,
        VobSubEncodeOptions {
            screen_width: sw,
            screen_height: sh,
            ..Default::default()
        },
    )
    .expect("PGS -> MKS");

    let (msw, msh, mks_cues) = decode_mks_cues(&mks);
    assert_eq!((msw, msh), (720, 480));
    assert_eq!(mks_cues.len(), 2);
    assert_close_ms(mks_cues[0].start_ms, 1000.0, 2.0, "pgs->mks cue0 start");
    assert_close_ms(mks_cues[1].start_ms, 3500.0, 2.0, "pgs->mks cue1 start");
    assert!(mks_cues.iter().all(|c| c.visible_pixels > 100));

    let dvb = encode_dvb(
        &cues,
        DvbEncodeOptions {
            screen_width: sw,
            screen_height: sh,
            bit_depth: DvbBitDepth::Bits4,
            framing: DvbFraming::Pes,
            ..Default::default()
        },
    )
    .expect("PGS -> DVB");
    let (dsw, dsh, dvb_cues) = decode_dvb_visible_cues(&dvb);
    assert_eq!((dsw, dsh), (720, 480));
    assert_eq!(dvb_cues.len(), 2);
    assert_close_ms(dvb_cues[0].start_ms, 1000.0, 2.0, "pgs->dvb cue0 start");
    assert_close_ms(dvb_cues[1].start_ms, 3500.0, 2.0, "pgs->dvb cue1 start");
    assert!(dvb_cues.iter().all(|c| c.visible_pixels > 100));
}

#[cfg(feature = "text")]
#[test]
fn transcode_dvb_to_pgs_and_vobsub_roundtrip() {
    let mut engine = make_text_engine();
    let srt = "\
1
00:00:01,200 --> 00:00:03,000
Broadcast DVB Subtitle One

2
00:00:04,000 --> 00:00:05,800
Broadcast DVB Subtitle Two
";

    let mut render_opts = TextRenderOptions::default();
    render_opts.default_style.font_size = 30.0;
    let dvb = encode_text_to_dvb(
        &mut engine,
        srt,
        Some(TextFormat::Srt),
        &render_opts,
        DvbEncodeOptions {
            screen_width: 720,
            screen_height: 576,
            bit_depth: DvbBitDepth::Bits8,
            framing: DvbFraming::Pes,
            ..Default::default()
        },
    )
    .expect("SRT -> DVB");

    let mut dvb_parser = DvbParser::new();
    dvb_parser.parse(&dvb);
    let (sw, sh, cues) = cues_from_dvb(&mut dvb_parser);
    assert_eq!((sw, sh), (720, 576));
    assert_eq!(cues.len(), 2);

    let pgs = encode_pgs(&cues, PgsEncodeOptions::new(sw, sh)).expect("DVB -> PGS");
    let (psw, psh, pgs_cues) = decode_pgs_visible_cues(&pgs);
    assert_eq!((psw, psh), (720, 576));
    assert_eq!(pgs_cues.len(), 2);
    assert_close_ms(pgs_cues[0].start_ms, 1200.0, 2.0, "dvb->pgs cue0 start");
    assert_close_ms(pgs_cues[1].start_ms, 4000.0, 2.0, "dvb->pgs cue1 start");
    assert!(pgs_cues.iter().all(|c| c.visible_pixels > 100));

    let vob = encode_vobsub(
        &cues,
        VobSubEncodeOptions {
            screen_width: sw,
            screen_height: sh,
            ..Default::default()
        },
    )
    .expect("DVB -> VobSub");
    let (vsw, vsh, vob_cues) = decode_vobsub_cues(&vob.idx, &vob.sub);
    assert_eq!((vsw, vsh), (720, 576));
    assert_eq!(vob_cues.len(), 2);
    assert_close_ms(vob_cues[0].start_ms, 1200.0, 2.0, "dvb->vobsub cue0 start");
    assert_close_ms(vob_cues[1].start_ms, 4000.0, 2.0, "dvb->vobsub cue1 start");
    assert!(vob_cues.iter().all(|c| c.visible_pixels > 100));
}

#[cfg(feature = "text")]
#[test]
fn external_tools_verify_text_rendered_pgs_vobsub_multitrack_mks_and_dvb() {
    let has_ffprobe = tool_installed("ffprobe", "-version");
    let has_ffmpeg = tool_installed("ffmpeg", "-version");
    let has_mkvinfo = tool_installed("mkvinfo", "--version");

    let mut engine = make_text_engine();
    let mut guard = TempFileGuard::new();

    let srt_en = "\
1
00:00:01,000 --> 00:00:03,000
<b>External Tool Verification</b>
Rendered from pure-Rust text engine.

2
00:00:04,000 --> 00:00:06,000
Second cue at 4.0 seconds.
";

    let srt_es = "\
1
00:00:01,000 --> 00:00:03,000
Verificacion de herramientas externas.

2
00:00:04,000 --> 00:00:06,000
Segundo subtitulo a los 4 segundos.
";

    let sup = encode_text_to_pgs(
        &mut engine,
        srt_en,
        Some(TextFormat::Srt),
        &TextRenderOptions::default(),
        PgsEncodeOptions {
            screen_width: 1920,
            screen_height: 1080,
            frame_rate: PgsFrameRate::Fps23_976,
            ..Default::default()
        },
    )
    .expect("generate .sup");
    let sup_path = guard.path("text.sup");
    std::fs::write(&sup_path, &sup).expect("write .sup");

    fn run_ffprobe(path: &Path, entries: &str, label: &str) -> String {
        let out = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                entries,
                "-of",
                "default=noprint_wrappers=1",
            ])
            .arg(path)
            .output()
            .unwrap_or_else(|e| panic!("run ffprobe on {label}: {e}"));
        assert!(
            out.status.success(),
            "ffprobe failed on {label}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn run_ffmpeg_dvdsub(guard: &mut TempFileGuard, in_path: &Path, out_name: &str, label: &str) {
        let out_path = guard.path(out_name);
        let out = Command::new("ffmpeg")
            .args(["-y", "-v", "error", "-err_detect", "explode", "-i"])
            .arg(in_path)
            .args(["-map", "0:s", "-c:s", "dvdsub", "-f", "matroska"])
            .arg(&out_path)
            .output()
            .unwrap_or_else(|e| panic!("run ffmpeg on {label}: {e}"));
        assert!(
            out.status.success(),
            "ffmpeg dvdsub decode failed on {label}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    if has_ffprobe {
        let stdout = run_ffprobe(&sup_path, "stream=codec_name:packet=pts_time", ".sup");
        assert!(
            stdout.contains("codec_name=hdmv_pgs_subtitle"),
            "ffprobe did not detect hdmv_pgs_subtitle:\n{stdout}"
        );
        assert!(
            stdout.contains("pts_time=1.000000") && stdout.contains("pts_time=4.000000"),
            "ffprobe missing expected PGS PTS timestamps:\n{stdout}"
        );
    }

    if has_ffmpeg {
        let out = Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-err_detect",
                "explode",
                "-f",
                "lavfi",
                "-i",
                "color=c=black:s=1920x1080:d=6.5:r=5",
                "-i",
            ])
            .arg(&sup_path)
            .args(["-filter_complex", "[0:v][1:s]overlay", "-f", "null", "-"])
            .output()
            .expect("run ffmpeg on .sup");
        assert!(
            out.status.success(),
            "ffmpeg pgssubdec decode failed on .sup: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let mut sd_render = TextRenderOptions {
        screen_width: 720,
        screen_height: 480,
        ..Default::default()
    };
    sd_render.default_style.font_size = 28.0;

    let vob = encode_text_to_vobsub(
        &mut engine,
        srt_en,
        Some(TextFormat::Srt),
        &sd_render,
        VobSubEncodeOptions::default(),
    )
    .expect("generate .idx/.sub");
    let idx_path = guard.path("text_vob.idx");
    let sub_path = idx_path.with_extension("sub");
    guard.paths.push(sub_path.clone());
    std::fs::write(&idx_path, &vob.idx).expect("write .idx");
    std::fs::write(&sub_path, &vob.sub).expect("write .sub");

    if has_ffprobe {
        let stdout = run_ffprobe(&idx_path, "stream=codec_name:packet=pts_time", ".idx/.sub");
        assert!(
            stdout.contains("codec_name=dvd_subtitle"),
            "ffprobe did not detect dvd_subtitle:\n{stdout}"
        );
    }

    if has_ffmpeg {
        run_ffmpeg_dvdsub(&mut guard, &idx_path, "reenc_vob.mks", ".idx/.sub");
    }

    let doc_en = libbitsub_core::text::parse_srt(srt_en).expect("parse en");
    let doc_es = libbitsub_core::text::parse_srt(srt_es).expect("parse es");
    let cues_en = engine
        .render_document(&doc_en, &sd_render)
        .expect("render en");
    let cues_es = engine
        .render_document(&doc_es, &sd_render)
        .expect("render es");

    let multi_mks = encode_vobsub_mks_multi(
        &[
            MksTrackInput {
                cues: cues_en,
                options: VobSubEncodeOptions {
                    language: "en".to_string(),
                    ..Default::default()
                },
                track_name: Some("English SDH".to_string()),
                language_bcp47: Some("en-US".to_string()),
                is_default: true,
                is_forced: false,
                compression: MksCompression::Zlib,
            },
            MksTrackInput {
                cues: cues_es,
                options: VobSubEncodeOptions {
                    language: "es".to_string(),
                    ..Default::default()
                },
                track_name: Some("Spanish".to_string()),
                language_bcp47: Some("es-ES".to_string()),
                is_default: false,
                is_forced: false,
                compression: MksCompression::Zlib,
            },
        ],
        MksEncodeOptions::default(),
    )
    .expect("generate multi-track .mks");

    let mks_path = guard.path("multitrack.mks");
    std::fs::write(&mks_path, &multi_mks).expect("write .mks");

    if has_mkvinfo {
        let out = Command::new("mkvinfo")
            .arg(&mks_path)
            .output()
            .expect("run mkvinfo on .mks");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success(),
            "mkvinfo failed on multi-track .mks:\n{stdout}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            stdout.contains("S_VOBSUB"),
            "mkvinfo missing S_VOBSUB:\n{stdout}"
        );
        assert!(
            stdout.contains("English SDH") && stdout.contains("Spanish"),
            "mkvinfo missing track names:\n{stdout}"
        );
    }

    if has_ffprobe {
        let stdout = run_ffprobe(
            &mks_path,
            "stream=codec_name:stream_tags=language,title",
            "multi-track .mks",
        );
        assert_eq!(
            stdout.matches("codec_name=dvd_subtitle").count(),
            2,
            "expected 2 dvd_subtitle tracks in ffprobe output:\n{stdout}"
        );
    }

    if has_ffmpeg {
        run_ffmpeg_dvdsub(&mut guard, &mks_path, "reenc_multi.mks", "multi-track .mks");
    }

    let dvb_pes = encode_text_to_dvb(
        &mut engine,
        srt_en,
        Some(TextFormat::Srt),
        &TextRenderOptions::default(),
        DvbEncodeOptions {
            screen_width: 1920,
            screen_height: 1080,
            bit_depth: DvbBitDepth::Bits8,
            framing: DvbFraming::Pes,
            page_id: 1,
            ..Default::default()
        },
    )
    .expect("generate .dvb PES");

    assert!(dvb_pes.starts_with(&[0x00, 0x00, 0x01, 0xBD]));
    let (_, _, dvb_cues) = decode_dvb_visible_cues(&dvb_pes);
    assert_eq!(dvb_cues.len(), 2);

    let dvb_ts = wrap_dvb_pes_in_mpegts(&dvb_pes, 1, true);
    let ts_path = guard.path("text_dvb.ts");
    std::fs::write(&ts_path, &dvb_ts).expect("write .ts");

    if has_ffprobe {
        let stdout = run_ffprobe(&ts_path, "stream=codec_name:packet=pts_time", "DVB .ts");
        assert!(
            stdout.contains("codec_name=dvb_subtitle"),
            "ffprobe did not detect dvb_subtitle:\n{stdout}"
        );
        assert!(
            stdout.contains("pts_time=1.000000") && stdout.contains("pts_time=4.000000"),
            "ffprobe missing expected DVB PTS timestamps:\n{stdout}"
        );
    }

    if has_ffmpeg {
        let out = Command::new("ffmpeg")
            .args(["-v", "error", "-err_detect", "explode", "-i"])
            .arg(&ts_path)
            .args([
                "-filter_complex",
                "color=s=1920x1080:d=6.5:r=5[bg];[bg][0:s:0]overlay",
                "-f",
                "null",
                "-",
            ])
            .output()
            .expect("run ffmpeg on DVB .ts");
        assert!(
            out.status.success(),
            "ffmpeg dvbsubdec decode failed on DVB stream: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
