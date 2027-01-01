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
        assert_eq!(pts, (0..75).map(|i| i * 40).collect::<Vec<_>>());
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
            "75 decoded AV1 frames, exact 40 ms PTS, seek command and attachment extraction OK"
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
        // Capture a single bounded one-second output from stdout, never a temporary media file.
        let out = Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=160x96:r=25:d=3",
                "-ss",
                &job.to_string(),
                "-t",
                "1",
                "-c:v",
                "libsvtav1",
                "-preset",
                "12",
                "-svtav1-params",
                "lp=2",
                "-flags",
                "+global_header",
                "-g",
                "25",
                "-f",
                "matroska",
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
                    let (id, mut track) = next(&mut tracks);
                    assert!(id == 0xae && tracks.is_empty());
                    let mut config = Vec::new();
                    while !track.is_empty() {
                        let (id, value) = next(&mut track);
                        if id != 0x73c5 {
                            config.extend(element(id, value));
                        }
                    }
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
                    assert!(compatible && offsets.len() == job);
                    let mut blocks = data;
                    assert_eq!(next(&mut blocks), (0xe7, &[0u8][..]));
                    let mut check = blocks;
                    let (id, block) = next(&mut check);
                    assert!(id == 0xa3 && block[0] == 0x81 && block[3] & 128 != 0);
                    offsets.push(file.stream_position()? - base);
                    let mut body = element(0xe7, &(job as u64 * 1000).to_be_bytes());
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
                element(0xb3, &(i as u64 * 1000).to_be_bytes()),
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
            element(0x4489, &3000f64.to_be_bytes()),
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
