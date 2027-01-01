//! Controlled SVT-AV1 pipe fixture only. No arbitrary input or production EBML parsing.
use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{Seek, SeekFrom, Write},
    process::Command,
};

const CLUSTER: u32 = 0x1f43b675;
const INFO: u32 = 0x1549a966;
const TRACKS: u32 = 0x1654ae6b;
const CUES: u32 = 0x1c53bb6b;
const ATTACHMENTS: u32 = 0x1941a469;
const RESERVED: usize = 512;

fn element(id: u32, data: &[u8]) -> Vec<u8> {
    let width = 4 - (id.leading_zeros() / 8) as usize;
    let mut bytes = id.to_be_bytes()[4 - width..].to_vec();
    bytes.extend((1u64 << 56 | data.len() as u64).to_be_bytes());
    bytes.extend(data);
    bytes
}

// Only finite elements within FFmpeg's unknown-length Segment.
fn next<'a>(src: &mut &'a [u8]) -> (u32, &'a [u8]) {
    let width = src[0].leading_zeros() as usize + 1;
    assert!(width <= 4);
    let id = src[..width].iter().fold(0u32, |a, &b| a << 8 | b as u32);
    let size_len = src[width].leading_zeros() as usize + 1;
    assert!(size_len <= 8);
    let head = width + size_len;
    let len = src[width..head]
        .iter()
        .fold(0usize, |a, &b| a << 8 | b as usize)
        & ((1 << (7 * size_len)) - 1);
    let data = &src[head..head + len];
    *src = &src[head + len..];
    (id, data)
}

fn main() -> std::io::Result<()> {
    let dir = env::temp_dir().join(format!("ephemera-{}", std::process::id()));
    let child = env::var("EPHEMERA_PROBE_PHASE").ok();
    if child.is_none() {
        fs::create_dir(&dir)?;
        env::set_current_dir(&dir)?;
        // One uninterrupted AAC source. Split only on 1024-sample ADTS packet boundaries.
        let source = Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "sine=f=621:r=48000:d=3",
                "-c:a",
                "aac",
                "-f",
                "adts",
                "-",
            ])
            .output()?;
        assert!(source.status.success());
        let mut packet = &source.stdout[..];
        let mut boundaries = vec![0];
        for _ in 0..136 {
            assert_eq!(packet[0], 255);
            let size = ((packet[3] as usize & 3) << 11)
                | ((packet[4] as usize) << 3)
                | (packet[5] as usize >> 5);
            packet = &packet[size..];
            boundaries.push(source.stdout.len() - packet.len());
        }
        // Omit the priming packet in both the fixture and its reference.
        fs::write(
            "reference.aac",
            &source.stdout[boundaries[1]..boundaries[136]],
        )?;
        for i in 0..3 {
            // Supply an AudioSpecificConfig before the streaming MKV header is emitted.
            let mut mux = Command::new("ffmpeg")
                .args([
                    "-v",
                    "error",
                    "-f",
                    "aac",
                    "-i",
                    "pipe:0",
                    "-c:a",
                    "copy",
                    "-bsf:a",
                    "aac_adtstoasc",
                    &format!("source-{i}.m4a"),
                ])
                .stdin(std::process::Stdio::piped())
                .spawn()?;
            mux.stdin
                .take()
                .unwrap()
                .write_all(&source.stdout[boundaries[1 + 45 * i]..boundaries[46 + 45 * i]])?;
            assert!(mux.wait()?.success());
        }
        for phase in ["interrupt", "resume"] {
            let result = Command::new(env::current_exe()?)
                .env("EPHEMERA_PROBE_PHASE", phase)
                .status()?;
            assert_eq!(
                result.code(),
                Some(if phase == "interrupt" { 42 } else { 0 })
            );
        }
        let probe = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                "v",
                "-show_entries",
                "frame=pts",
                "-of",
                "csv=p=0",
                "video.mkv",
            ])
            .output()?;
        assert!(probe.status.success() && probe.stderr.is_empty());
        let pts: Vec<_> = std::str::from_utf8(&probe.stdout)
            .unwrap()
            .lines()
            .map(|line| line.parse::<u64>().unwrap())
            .collect();
        assert_eq!(pts, (0..72).map(|i| i * 40).collect::<Vec<_>>());
        let mut reference_audio = None;
        for input in ["reference.aac", "video.mkv"] {
            let audio = Command::new("ffmpeg")
                .args([
                    "-v", "error", "-xerror", "-i", input, "-map", "0:a:0", "-f", "s16le", "-",
                ])
                .output()?;
            assert!(audio.status.success());
            assert_eq!(audio.stdout.len(), 135 * 1024 * 2);
            if let Some(original) = reference_audio {
                assert!(
                    audio.stdout == original,
                    "decoded audio differs from source"
                );
            }
            reference_audio = Some(audio.stdout);
        }
        let audio_pts = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-select_streams",
                "a:0",
                "-show_entries",
                "packet=pts",
                "-of",
                "csv=p=0",
                "video.mkv",
            ])
            .output()?;
        assert!(audio_pts.status.success());
        let actual: Vec<_> = std::str::from_utf8(&audio_pts.stdout)
            .unwrap()
            .lines()
            .map(|line| line.parse::<u64>().unwrap())
            .collect();
        assert_eq!(
            actual,
            (0..135).map(|i| (i * 64 + 1) / 3).collect::<Vec<_>>()
        );
        println!("135 AAC packets, exact rounded PTS, 138240 PCM samples match continuous decode");
        let decode = Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-xerror",
                "-dump_attachment:t:0",
                "out.json",
                "-ss",
                "2.2",
                "-i",
                "video.mkv",
                "-map",
                "0:v",
                "-f",
                "null",
                "-",
            ])
            .status()?;
        assert!(decode.success());
        assert_eq!(fs::read("out.json")?, br#"{"fixture":true}"#);
        println!(
            "72 decoded AV1 frames, exact 40 ms PTS, seek command and attachment extraction OK"
        );
        env::set_current_dir(env::temp_dir())?;
        fs::remove_dir_all(dir)?;
        return Ok(());
    }
    let interrupted = child.as_deref() == Some("interrupt");
    assert!(interrupted || child.as_deref() == Some("resume"));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(interrupted)
        .open("video.mkv")?;
    let mut offsets = Vec::<u64>::new();
    let (mut base, mut track_pos) = (0, 0);
    let mut reference = Vec::new();
    if !interrupted {
        let checkpoint = fs::read_to_string("checkpoint")?;
        let mut fields = checkpoint
            .split_whitespace()
            .map(|v| v.parse::<u64>().unwrap());
        base = fields.next().unwrap();
        track_pos = fields.next().unwrap();
        let end = fields.next().unwrap();
        offsets.extend(fields);
        reference = fs::read("config")?;
        println!(
            "discarded {} uncommitted bytes",
            file.metadata()?.len() - end
        );
        file.set_len(end)?;
        file.seek(SeekFrom::End(0))?;
    }
    for job in offsets.len()..3 {
        // Capture a single bounded 960 ms output from stdout, never a temporary media file.
        let out = Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                &format!("testsrc2=s=160x96:r=25:d=3,trim=start_frame={}:end_frame={},setpts=PTS-STARTPTS",job*24,(job+1)*24),
                "-i",
                &format!("source-{job}.m4a"),
                "-map",
                "0:v",
                "-map",
                "1:a",
                "-c:a",
                "copy",
                "-c:v",
                "libsvtav1",
                "-preset",
                "12",
                "-svtav1-params",
                "lp=2",
                "-flags",
                "+global_header",
                "-g",
                "24",
                "-f",
                "matroska",
                "-avoid_negative_ts",
                "disabled",
                "-live",
                "1",
                "-write_crc32",
                "0",
                "-",
            ])
            .output()?;
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let mut src = out.stdout.as_slice();
        assert_eq!(next(&mut src).0, 0x1a45dfa3);
        assert_eq!(
            &src[..12],
            b"\x18\x53\x80\x67\x01\xff\xff\xff\xff\xff\xff\xff"
        );
        src = &src[12..];
        if job == 0 {
            file.write_all(&out.stdout[..out.stdout.len() - src.len()])?;
            base = file.stream_position()?;
            file.write_all(&element(0xec, &vec![0; RESERVED - 9]))?;
        }
        let mut compatible = false;
        while !src.is_empty() {
            let (id, data) = next(&mut src);
            match id {
                TRACKS => {
                    let mut tracks = data;
                    let mut config = Vec::new();
                    for _ in 0..2 {
                        let (id, mut track) = next(&mut tracks);
                        assert_eq!(id, 0xae);
                        while !track.is_empty() {
                            let (id, value) = next(&mut track);
                            if id != 0x73c5 {
                                config.extend(element(id, value));
                            }
                        }
                    }
                    assert!(tracks.is_empty());
                    if job == 0 {
                        track_pos = file.stream_position()? - base;
                        file.write_all(&element(TRACKS, data))?;
                        reference = config.clone();
                        fs::write("config", &reference)?;
                    }
                    assert_eq!(reference, config);
                    compatible = true;
                }
                CLUSTER => {
                    assert!(compatible);
                    let mut blocks = data;
                    let (id, ts) = next(&mut blocks);
                    assert!(id == 0xe7 && (1..=8).contains(&ts.len()));
                    let local = ts.iter().fold(0u64, |t, &byte| t << 8 | byte as u64);
                    // A job may contain more than one cluster. Cue its first video keyframe.
                    if offsets.len() == job {
                        let mut check = blocks;
                        while !check.is_empty() {
                            let (id, block) = next(&mut check);
                            assert_eq!(id, 0xa3);
                            if block[0] == 0x81 {
                                assert!(block[3] & 128 != 0);
                                assert_eq!(
                                    local as i64 + i16::from_be_bytes([block[1], block[2]]) as i64,
                                    0
                                );
                                offsets.push(file.stream_position()? - base);
                                break;
                            }
                        }
                    }
                    let mut body = element(0xe7, &(job as u64 * 960 + local).to_be_bytes());
                    body.extend(blocks);
                    let bytes = element(CLUSTER, &body);
                    if interrupted && job == 1 {
                        file.write_all(&bytes[..bytes.len() / 2])?;
                        file.sync_data()?;
                        std::process::exit(42);
                    }
                    file.write_all(&bytes)?;
                }
                _ => {}
            }
        }
        assert_eq!(offsets.len(), job + 1);
        file.sync_all()?;
        let mut journal = File::create("next")?;
        writeln!(
            journal,
            "{base} {track_pos} {} {}",
            file.stream_position()?,
            offsets
                .iter()
                .map(|x| x.to_string())
                .collect::<Vec<_>>()
                .join(" ")
        )?;
        journal.sync_all()?;
        fs::rename("next", "checkpoint")?;
        File::open(".")?.sync_all()?;
    }
    let tail = file.stream_position()?;
    let mut cues = Vec::new();
    for (i, pos) in offsets.iter().enumerate() {
        let location = [element(0xf7, &[1]), element(0xf1, &pos.to_be_bytes())].concat();
        cues.extend(element(
            0xbb,
            &[
                element(0xb3, &(i as u64 * 960).to_be_bytes()),
                element(0xb7, &location),
            ]
            .concat(),
        ));
    }
    file.write_all(&element(CUES, &cues))?;
    let assets = file.stream_position()? - base;
    let item = [
        element(0x466e, b"metadata.json"),
        element(0x4660, b"application/json"),
        element(0x46ae, &[1]),
        element(0x465c, br#"{"fixture":true}"#),
    ]
    .concat();
    file.write_all(&element(ATTACHMENTS, &element(0x61a7, &item)))?;
    let end = file.stream_position()?;
    let info = element(
        INFO,
        &[
            element(0x2ad7b1, &1_000_000u32.to_be_bytes()),
            element(0x4489, &2880f64.to_be_bytes()),
            element(0x4d80, b"Ephemera"),
            element(0x5741, b"probe"),
        ]
        .concat(),
    );
    let info_pos = RESERVED - info.len();
    let mut index = Vec::new();
    for (id, pos) in [
        (INFO, info_pos as u64),
        (TRACKS, track_pos),
        (CUES, tail - base),
        (ATTACHMENTS, assets),
    ] {
        index.extend(element(
            0x4dbb,
            &[
                element(0x53ab, &id.to_be_bytes()),
                element(0x53ac, &pos.to_be_bytes()),
            ]
            .concat(),
        ));
    }
    let head = element(0x114d9b74, &index);
    file.seek(SeekFrom::Start(base))?;
    file.write_all(&head)?;
    file.write_all(&element(0xec, &vec![0; info_pos - head.len() - 9]))?;
    file.write_all(&info)?;
    assert_eq!(file.stream_position()?, base + RESERVED as u64);
    file.sync_all()?;
    println!(
        "finalization wrote {RESERVED} header bytes and {} tail bytes, total file {end}",
        end - tail
    );
    Ok(())
}
