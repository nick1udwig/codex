use base64::Engine as _;
use std::collections::HashMap;
use std::fmt;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::Read;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::time::Duration;
use std::time::Instant;

const KITTY_CLIPBOARD_MODE_QUERY: &[u8] = b"\x1b[?5522$p";
const OSC5522_PREFIX: &[u8] = b"\x1b]5522;";
const REQUESTED_IMAGE_MIME_TYPES: [&str; 4] =
    ["image/png", "image/jpeg", "image/webp", "image/gif"];
// This path is used for remote terminal clipboard reads over SSH, so tolerate slower
// round trips and larger image payloads than we would for a local clipboard probe.
const SUPPORT_QUERY_TIMEOUT: Duration = Duration::from_secs(1);
const READ_TIMEOUT: Duration = Duration::from_secs(10);
const BEL: u8 = 0x07;
const ESC: u8 = 0x1b;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TerminalClipboardImage {
    pub(crate) bytes: Vec<u8>,
    pub(crate) mime_type: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TerminalClipboardImageError {
    Unsupported(String),
    NoImage,
    ReadFailed(String),
}

impl fmt::Display for TerminalClipboardImageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TerminalClipboardImageError::Unsupported(msg) => write!(f, "{msg}"),
            TerminalClipboardImageError::NoImage => {
                write!(f, "remote terminal clipboard does not contain an image")
            }
            TerminalClipboardImageError::ReadFailed(msg) => write!(f, "{msg}"),
        }
    }
}

pub(crate) fn read_image_from_terminal_clipboard()
-> Result<TerminalClipboardImage, TerminalClipboardImageError> {
    let mut tty = open_controlling_tty()?;
    write_tty_request(&mut tty, KITTY_CLIPBOARD_MODE_QUERY)?;

    if !wait_for_mode_report(&mut tty)? {
        return Err(TerminalClipboardImageError::Unsupported(
            "terminal does not support remote clipboard reads".into(),
        ));
    }

    let payload =
        base64::engine::general_purpose::STANDARD.encode(REQUESTED_IMAGE_MIME_TYPES.join(" "));
    let request = format!("\x1b]5522;type=read;{payload}\x1b\\");
    write_tty_request(&mut tty, request.as_bytes())?;
    wait_for_clipboard_image(&mut tty)
}

fn open_controlling_tty() -> Result<File, TerminalClipboardImageError> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
        .map_err(|err| {
            TerminalClipboardImageError::ReadFailed(format!(
                "failed to open /dev/tty for terminal clipboard fallback: {err}"
            ))
        })
}

fn write_tty_request(tty: &mut File, request: &[u8]) -> Result<(), TerminalClipboardImageError> {
    let wrapped = if std::env::var_os("TMUX").is_some() {
        wrap_for_tmux(request)
    } else {
        request.to_vec()
    };
    tty.write_all(&wrapped).map_err(|err| {
        TerminalClipboardImageError::ReadFailed(format!(
            "failed to write terminal clipboard request: {err}"
        ))
    })?;
    tty.flush().map_err(|err| {
        TerminalClipboardImageError::ReadFailed(format!(
            "failed to flush terminal clipboard request: {err}"
        ))
    })
}

fn wrap_for_tmux(request: &[u8]) -> Vec<u8> {
    let mut wrapped = Vec::with_capacity(request.len() + 16);
    wrapped.extend_from_slice(b"\x1bPtmux;");
    for &byte in request {
        if byte == ESC {
            wrapped.push(ESC);
        }
        wrapped.push(byte);
    }
    wrapped.extend_from_slice(b"\x1b\\");
    wrapped
}

fn wait_for_mode_report(tty: &mut File) -> Result<bool, TerminalClipboardImageError> {
    let deadline = Instant::now() + SUPPORT_QUERY_TIMEOUT;
    let mut buffer = Vec::new();

    loop {
        if let Some((consumed, supported)) = next_mode_report(&buffer)? {
            buffer.drain(..consumed);
            return Ok(supported);
        }
        if !read_more_from_tty(tty, &mut buffer, deadline)? {
            return Err(TerminalClipboardImageError::Unsupported(
                "terminal did not respond to the clipboard capability query".into(),
            ));
        }
    }
}

fn wait_for_clipboard_image(
    tty: &mut File,
) -> Result<TerminalClipboardImage, TerminalClipboardImageError> {
    let deadline = Instant::now() + READ_TIMEOUT;
    let mut buffer = Vec::new();
    let mut images_by_mime: HashMap<String, Vec<u8>> = HashMap::new();

    loop {
        while let Some((consumed, packet)) = next_osc5522_packet(&buffer)? {
            buffer.drain(..consumed);
            match packet {
                KittyClipboardPacket::ReadOk => {}
                KittyClipboardPacket::ReadData { mime_type, bytes } => {
                    if REQUESTED_IMAGE_MIME_TYPES.contains(&mime_type.as_str()) {
                        images_by_mime.entry(mime_type).or_default().extend(bytes);
                    }
                }
                KittyClipboardPacket::ReadDone => {
                    return pick_preferred_image(images_by_mime);
                }
                KittyClipboardPacket::ReadError(status) => {
                    return Err(map_read_error_status(&status));
                }
            }
        }

        if !read_more_from_tty(tty, &mut buffer, deadline)? {
            return Err(TerminalClipboardImageError::ReadFailed(
                "timed out waiting for terminal clipboard data".into(),
            ));
        }
    }
}

fn pick_preferred_image(
    mut images_by_mime: HashMap<String, Vec<u8>>,
) -> Result<TerminalClipboardImage, TerminalClipboardImageError> {
    for mime_type in REQUESTED_IMAGE_MIME_TYPES {
        if let Some(bytes) = images_by_mime.remove(mime_type)
            && !bytes.is_empty()
        {
            return Ok(TerminalClipboardImage {
                bytes,
                mime_type: mime_type.to_string(),
            });
        }
    }

    Err(TerminalClipboardImageError::NoImage)
}

fn map_read_error_status(status: &str) -> TerminalClipboardImageError {
    match status {
        "ENOSYS" => TerminalClipboardImageError::Unsupported(
            "terminal rejected the remote clipboard read request".into(),
        ),
        "EPERM" | "EACCES" => TerminalClipboardImageError::ReadFailed(
            "terminal denied access to the local clipboard".into(),
        ),
        "ECANCELED" => {
            TerminalClipboardImageError::ReadFailed("terminal clipboard read was cancelled".into())
        }
        "EBUSY" => TerminalClipboardImageError::ReadFailed("terminal clipboard is busy".into()),
        other => TerminalClipboardImageError::ReadFailed(format!(
            "terminal clipboard returned status {other}"
        )),
    }
}

fn read_more_from_tty(
    tty: &mut File,
    buffer: &mut Vec<u8>,
    deadline: Instant,
) -> Result<bool, TerminalClipboardImageError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Ok(false);
    }

    let timeout_ms = remaining.as_millis().min(i32::MAX as u128) as i32;
    let mut pollfd = libc::pollfd {
        fd: tty.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };

    let poll_result = unsafe { libc::poll(&mut pollfd, 1, timeout_ms) };
    if poll_result < 0 {
        return Err(TerminalClipboardImageError::ReadFailed(format!(
            "failed to poll terminal clipboard response: {}",
            std::io::Error::last_os_error()
        )));
    }
    if poll_result == 0 {
        return Ok(false);
    }

    let mut chunk = [0_u8; 4096];
    match tty.read(&mut chunk) {
        Ok(0) => Ok(false),
        Ok(n) => {
            buffer.extend_from_slice(&chunk[..n]);
            Ok(true)
        }
        Err(err) => Err(TerminalClipboardImageError::ReadFailed(format!(
            "failed to read terminal clipboard response: {err}"
        ))),
    }
}

fn next_mode_report(buffer: &[u8]) -> Result<Option<(usize, bool)>, TerminalClipboardImageError> {
    let Some(start) = find_subsequence(buffer, b"\x1b[?5522;") else {
        return Ok(None);
    };
    let report = &buffer[start + b"\x1b[?5522;".len()..];
    let Some(end_rel) = find_subsequence(report, b"$y") else {
        return Ok(None);
    };

    let value = std::str::from_utf8(&report[..end_rel]).map_err(|err| {
        TerminalClipboardImageError::ReadFailed(format!(
            "terminal returned an invalid clipboard capability report: {err}"
        ))
    })?;
    let supported = match value {
        "0" => false,
        "1" | "2" | "3" | "4" => true,
        other => {
            return Err(TerminalClipboardImageError::ReadFailed(format!(
                "terminal returned an unexpected clipboard capability report value {other}"
            )));
        }
    };

    Ok(Some((
        start + b"\x1b[?5522;".len() + end_rel + b"$y".len(),
        supported,
    )))
}

fn next_osc5522_packet(
    buffer: &[u8],
) -> Result<Option<(usize, KittyClipboardPacket)>, TerminalClipboardImageError> {
    let Some(start) = find_subsequence(buffer, OSC5522_PREFIX) else {
        return Ok(None);
    };
    let packet = &buffer[start + OSC5522_PREFIX.len()..];
    let Some((end_rel, terminator_len)) = find_osc_terminator(packet) else {
        return Ok(None);
    };

    let packet = parse_osc5522_packet(&packet[..end_rel])?;
    Ok(Some((
        start + OSC5522_PREFIX.len() + end_rel + terminator_len,
        packet,
    )))
}

fn parse_osc5522_packet(
    packet: &[u8],
) -> Result<KittyClipboardPacket, TerminalClipboardImageError> {
    let (metadata_bytes, payload) = if let Some(idx) = packet.iter().position(|byte| *byte == b';')
    {
        (&packet[..idx], &packet[idx + 1..])
    } else {
        (packet, &[][..])
    };

    let metadata = std::str::from_utf8(metadata_bytes).map_err(|err| {
        TerminalClipboardImageError::ReadFailed(format!(
            "terminal returned an invalid clipboard metadata header: {err}"
        ))
    })?;

    let mut status = None;
    let mut mime_type = None;

    for part in metadata.split(':') {
        if part == "type=read" {
            continue;
        }
        if let Some(value) = part.strip_prefix("status=") {
            status = Some(value);
            continue;
        }
        if let Some(value) = part.strip_prefix("mime=") {
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(value)
                .map_err(|err| {
                    TerminalClipboardImageError::ReadFailed(format!(
                        "terminal returned an invalid clipboard MIME value: {err}"
                    ))
                })?;
            let decoded = String::from_utf8(decoded).map_err(|err| {
                TerminalClipboardImageError::ReadFailed(format!(
                    "terminal returned a non-UTF-8 clipboard MIME value: {err}"
                ))
            })?;
            mime_type = Some(decoded);
            continue;
        }
    }

    match status {
        Some("OK") => Ok(KittyClipboardPacket::ReadOk),
        Some("DONE") => Ok(KittyClipboardPacket::ReadDone),
        Some("DATA") => {
            let mime_type = mime_type.ok_or_else(|| {
                TerminalClipboardImageError::ReadFailed(
                    "terminal clipboard response omitted the image MIME type".into(),
                )
            })?;
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(payload)
                .map_err(|err| {
                    TerminalClipboardImageError::ReadFailed(format!(
                        "terminal returned invalid base64 clipboard data: {err}"
                    ))
                })?;
            Ok(KittyClipboardPacket::ReadData { mime_type, bytes })
        }
        Some(other) => Ok(KittyClipboardPacket::ReadError(other.to_string())),
        None => Err(TerminalClipboardImageError::ReadFailed(
            "terminal clipboard response omitted a status field".into(),
        )),
    }
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn find_osc_terminator(buffer: &[u8]) -> Option<(usize, usize)> {
    for (idx, byte) in buffer.iter().enumerate() {
        if *byte == BEL {
            return Some((idx, 1));
        }
        if *byte == ESC && buffer.get(idx + 1) == Some(&b'\\') {
            return Some((idx, 2));
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum KittyClipboardPacket {
    ReadOk,
    ReadData { mime_type: String, bytes: Vec<u8> },
    ReadDone,
    ReadError(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    use pretty_assertions::assert_eq;

    #[test]
    fn parses_supported_mode_report() {
        let report = b"\x1b[?5522;2$y";
        assert_eq!(
            next_mode_report(report).expect("mode report"),
            Some((11, true))
        );
    }

    #[test]
    fn parses_unsupported_mode_report() {
        let report = b"\x1b[?5522;0$y";
        assert_eq!(
            next_mode_report(report).expect("mode report"),
            Some((11, false))
        );
    }

    #[test]
    fn parses_data_packet() {
        let mime = base64::engine::general_purpose::STANDARD.encode("image/png");
        let payload = base64::engine::general_purpose::STANDARD.encode(b"png-bytes");
        let packet = format!("\x1b]5522;type=read:status=DATA:mime={mime};{payload}\x1b\\");
        let parsed = next_osc5522_packet(packet.as_bytes())
            .expect("packet parse")
            .expect("packet");

        assert_eq!(
            parsed,
            (
                packet.len(),
                KittyClipboardPacket::ReadData {
                    mime_type: "image/png".to_string(),
                    bytes: b"png-bytes".to_vec(),
                },
            )
        );
    }

    #[test]
    fn parses_done_packet_with_bell_terminator() {
        let packet = b"\x1b]5522;type=read:status=DONE\x07";
        assert_eq!(
            next_osc5522_packet(packet).expect("packet parse"),
            Some((packet.len(), KittyClipboardPacket::ReadDone))
        );
    }

    #[test]
    fn picks_first_requested_image_type() {
        let mut images_by_mime = HashMap::new();
        images_by_mime.insert("image/jpeg".to_string(), b"jpeg".to_vec());
        images_by_mime.insert("image/png".to_string(), b"png".to_vec());

        assert_eq!(
            pick_preferred_image(images_by_mime).expect("preferred image"),
            TerminalClipboardImage {
                bytes: b"png".to_vec(),
                mime_type: "image/png".to_string(),
            }
        );
    }
}
