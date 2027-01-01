//! Bounded FFmpeg subprocesses for original MPEG-TS source bytes.

use ephemerad::recording::Result;
use std::{io, process::Stdio, time::Duration};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::time::timeout;

use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
pub(crate) struct Probe {
    pub streams: Vec<Value>,
    pub packets: Vec<Packet>,
}

#[derive(Deserialize)]
pub(crate) struct Packet {
    pub stream_index: u64,
    pub pts: Option<i64>,
    pub dts: Option<i64>,
    pub duration: Option<i64>,
    pub flags: String,
}

pub(crate) fn ratio(value: &Value) -> Option<(u32, u32)> {
    let (a, b) = value.as_str()?.split_once('/')?;
    let (a, b) = (a.parse().ok()?, b.parse().ok()?);
    (a > 0 && b > 0).then_some((a, b))
}

pub(crate) async fn probe(data: &[u8], decode: bool) -> Result<Vec<u8>> {
    let mut command = Command::new("ffprobe");
    command.args(["-v", "error", "-protocol_whitelist", "pipe", "-f", "mpegts"]);
    if decode {
        command.args(["-count_frames", "-show_entries",
            "stream=codec_type,codec_name,width,height,avg_frame_rate,nb_read_frames,sample_rate,channels"]);
    } else {
        // Demux packets for timing and completeness without decoding every
        // frame of every channel. The standalone verification probe decodes.
        command.args(["-show_entries",
            "packet=stream_index,pts,dts,duration,flags:stream=index,codec_type,codec_name,width,height,avg_frame_rate,r_frame_rate,time_base,sample_rate,channels:stream_tags=language"]);
    }
    command.args(["-of", "json", "pipe:0"]);
    run(&mut command, data, 2 << 20).await
}

async fn bounded(pipe: impl AsyncRead + Unpin, limit: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    pipe.take(limit + 1).read_to_end(&mut bytes).await?;
    if bytes.len() as u64 > limit {
        return Err(io::Error::other("unexpected media process output"));
    }
    Ok(bytes)
}

/// Drain both pipes while writing. Fail as soon as either pipe exceeds its
/// limit so a blocked writer cannot hold a worker until the timeout. Both
/// tools run at log level error, so any stderr is a failed request.
pub(crate) async fn run(command: &mut Command, data: &[u8], limit: u64) -> Result<Vec<u8>> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| "could not start media process")?;
    let mut input = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let (_, output, _, status) = timeout(Duration::from_secs(15), async {
        tokio::try_join!(
            async move { input.write_all(data).await },
            bounded(stdout, limit),
            bounded(stderr, 0),
            child.wait()
        )
    })
    .await
    .map_err(|_| "media process timed out")??;
    if !status.success() {
        return Err("media process rejected segment".into());
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pipe_limits_stop_a_producer_and_allow_full_duplex_io() {
        let data = vec![42; 512 * 1024];
        let copied = run(&mut Command::new("cat"), &data, data.len() as u64)
            .await
            .unwrap();
        assert_eq!(copied, data);
        let producer = &mut Command::new("head");
        producer.args(["-c", "1048576", "/dev/zero"]);
        let result = timeout(Duration::from_secs(3), run(producer, &[], 1024))
            .await
            .expect("a full pipe must cancel the child promptly");
        assert!(result.is_err());
    }
}
