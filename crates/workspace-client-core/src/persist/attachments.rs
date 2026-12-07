//! Validate byte snapshots supplied by an authorized platform picker, never UI paths.
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::Serialize;
#[derive(Clone, Debug)]
pub struct AttachmentInput {
    pub name: String,
    pub bytes: Vec<u8>,
}
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentRef {
    pub name: String,
    pub mime_type: String,
    pub data: String,
}
pub fn snapshot(files: &[AttachmentInput]) -> Result<Vec<AttachmentRef>, &'static str> {
    if files.len() > workspace_protocol::ATTACHMENT_FILES {
        return Err("Attach at most 8 files.");
    }
    let mut total = 0usize;
    let mut out = Vec::new();
    for f in files {
        if f.name.is_empty()
            || f.name.chars().count() > 255
            || f.name
                .chars()
                .any(|c| c.is_control() || c == '\\' || c == '/')
        {
            return Err("This filename is unavailable.");
        }
        total = total
            .checked_add(f.bytes.len())
            .ok_or("Attachments must total 4 MiB or less.")?;
        if total > workspace_protocol::ATTACHMENT_BYTES {
            return Err("Attachments must total 4 MiB or less.");
        }
        let mime = if f.bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            "image/png"
        } else if f.bytes.starts_with(b"\xff\xd8\xff") {
            "image/jpeg"
        } else {
            "application/octet-stream"
        };
        out.push(AttachmentRef {
            name: f.name.clone(),
            mime_type: mime.into(),
            data: STANDARD.encode(&f.bytes),
        });
    }
    Ok(out)
}
pub fn clipboard_png(bytes: &[u8]) -> Result<AttachmentRef, &'static str> {
    if bytes.len() > workspace_protocol::ATTACHMENT_BYTES {
        return Err("This clipboard image is over the 4 MiB limit for attachments.");
    }
    Ok(AttachmentRef {
        name: "clipboard.png".into(),
        mime_type: "image/png".into(),
        data: STANDARD.encode(bytes),
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn limits_and_bytes() {
        let v = snapshot(&[AttachmentInput {
            name: "a".into(),
            bytes: b"abc".to_vec(),
        }])
        .unwrap();
        assert_eq!(v[0].data, "YWJj");
        assert!(snapshot(&vec![
            AttachmentInput {
                name: "a".into(),
                bytes: vec![]
            };
            9
        ])
        .is_err());
        assert!(snapshot(&[AttachmentInput {
            name: "../x".into(),
            bytes: vec![]
        }])
        .is_err());
        assert!(clipboard_png(&vec![0; workspace_protocol::ATTACHMENT_BYTES + 1]).is_err());
    }
}
