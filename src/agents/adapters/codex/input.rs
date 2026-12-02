//! Stable Codex UserInput parts, exclusively from checked Gateway uploads.
use std::io::Read as _;
use std::path::Path;

use serde_json::{json, Value};

use super::inbox::file_entry;
use crate::agents::ports::agent::{append_attachment_paths, AgentError, AttachmentMode};
use crate::agents::use_cases::prompt_service::checked_attachments;
use crate::platform::uploads::{
    sniff_upload_kind, sniff_video_upload_kind, MAX_UPLOAD_BYTES, MAX_VIDEO_UPLOAD_BYTES,
};

const MAX_ATTACHMENTS: usize = 16;

pub(super) fn text_input(text: &str) -> Vec<Value> {
    if text.is_empty() {
        Vec::new()
    } else {
        vec![json!({"type":"text","text":text,"text_elements":[]})]
    }
}

/// A checked prompt: the Codex `UserInput` list, and its uploads as OpenCode
/// lists a prompt's files (`{uri, name, mime?}`), for the Gateway inbox.
#[derive(Debug, Default)]
pub(super) struct Prepared {
    pub input: Vec<Value>,
    pub files: Vec<Value>,
}

pub(super) async fn prepare(text: &str, attachments: &[String]) -> Result<Prepared, AgentError> {
    if attachments.is_empty() {
        return Ok(Prepared {
            input: text_input(text),
            files: Vec::new(),
        });
    }
    if attachments.len() > MAX_ATTACHMENTS {
        return Err(invalid("at most 16 uploads are allowed"));
    }
    let uploads = crate::uploads_dir().map_err(|_| invalid("upload directory unavailable"))?;
    let text = text.to_owned();
    let attachments = attachments.to_vec();
    tokio::task::spawn_blocking(move || upload_parts(&text, &attachments, &uploads))
        .await
        .map_err(|_| invalid("upload inspection failed"))?
}

fn invalid(reason: &str) -> AgentError {
    AgentError::InvalidRequest(format!("Codex attachment: {reason}"))
}

#[cfg(test)]
fn upload_input(
    text: &str,
    attachments: &[String],
    uploads: &Path,
) -> Result<Vec<Value>, AgentError> {
    upload_parts(text, attachments, uploads).map(|prepared| prepared.input)
}

fn upload_parts(
    text: &str,
    attachments: &[String],
    uploads: &Path,
) -> Result<Prepared, AgentError> {
    if attachments.len() > MAX_ATTACHMENTS {
        return Err(invalid("at most 16 uploads are allowed"));
    }
    // Repeat the service boundary check for internal callers too. In particular
    // changing to native parts must not allow Native's arbitrary URL/data inputs.
    let checked = checked_attachments(AttachmentMode::NativeUploads, attachments, uploads)?;
    let mut images = Vec::new();
    let mut documents = Vec::new();
    let mut files = Vec::new();
    for path in checked {
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let file = options
            .open(&path)
            .map_err(|_| invalid("upload is unreadable"))?;
        let metadata = file
            .metadata()
            .map_err(|_| invalid("upload is unreadable"))?;
        if !metadata.is_file()
            || metadata.len() == 0
            || metadata.len() > MAX_VIDEO_UPLOAD_BYTES as u64
        {
            return Err(invalid(
                "uploads must be regular nonempty files of at most 64 MiB",
            ));
        }
        let mut head = Vec::new();
        file.take(8 * 1024)
            .read_to_end(&mut head)
            .map_err(|_| invalid("upload is unreadable"))?;
        match sniff_upload_kind(&head).map(|kind| kind.mime) {
            Some(mime @ ("image/png" | "image/jpeg" | "image/webp" | "image/gif"))
                if metadata.len() <= MAX_UPLOAD_BYTES as u64 =>
            {
                files.push(file_entry(&path, Some(mime)));
                // The verified daemon/private app-server is on the same host.
                // Official localImage loads image bytes; a text path does not.
                images.push(json!({"type":"localImage","path":path}));
            }
            Some(mime) => {
                files.push(file_entry(&path, Some(mime)));
                documents.push(path);
            }
            None => {
                let sniffed_mime = sniff_video_upload_kind(&head).map(|kind| kind.mime);
                files.push(file_entry(&path, sniffed_mime));
                documents.push(path);
            }
        }
    }
    let mut input = text_input(&append_attachment_paths(text, &documents));
    input.extend(images);
    Ok(Prepared { input, files })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::adapters::codex::{
        tests::{golden, Fixture},
        CodexDriver,
    };
    use crate::agents::domain::AgentSessionId;
    use crate::agents::ports::agent::AgentPort;
    use crate::agents::use_cases::PromptService;
    use std::sync::{Arc, Mutex};

    struct Files(Vec<std::path::PathBuf>);
    impl Files {
        fn new() -> Self {
            Self(Vec::new())
        }
        fn add(&mut self, dir: &Path, extension: &str, bytes: &[u8]) -> String {
            std::fs::create_dir_all(dir).unwrap();
            let path = dir.join(format!("{}.{}", uuid::Uuid::new_v4(), extension));
            std::fs::write(&path, bytes).unwrap();
            self.0.push(path.clone());
            path.canonicalize().unwrap().to_str().unwrap().to_owned()
        }
    }
    impl Drop for Files {
        fn drop(&mut self) {
            for p in &self.0 {
                let _ = std::fs::remove_file(p);
            }
        }
    }

    #[test]
    fn codex_upload_parts_use_content_type_and_keep_only_documents_in_text() {
        let mut files = Files::new();
        let root = crate::ensure_uploads_dir().unwrap();
        let png = files.add(&root, "png", b"\x89PNG\r\n\x1a\nsynthetic");
        let webp = files.add(&root, "webp", b"RIFF\x24\x00\x00\x00WEBPVP8 ");
        let document = files.add(&root, "txt", b"synthetic document");
        let input = upload_input(
            "inspect",
            &[png.clone(), document.clone(), webp.clone()],
            &root,
        )
        .unwrap();
        assert_eq!(
            input,
            vec![
                json!({"type":"text","text":format!("inspect\n\nAttached files (on this host):\n- {document}"),"text_elements":[]}),
                json!({"type":"localImage","path":png}),
                json!({"type":"localImage","path":webp})
            ]
        );
        assert_eq!(
            upload_input("", std::slice::from_ref(&png), &root).unwrap(),
            vec![json!({"type":"localImage","path":png})]
        );
        // The inbox lists every upload in the order given, as OpenCode does.
        let files = upload_parts("inspect", &[png.clone(), document.clone()], &root)
            .unwrap()
            .files;
        let name = |path: &str| {
            Path::new(path)
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned()
        };
        assert_eq!(
            files,
            vec![
                json!({"uri":format!("file://{png}"),"name":name(&png),"mime":"image/png"}),
                json!({"uri":format!("file://{document}"),"name":name(&document)}),
            ]
        );
    }

    #[test]
    fn codex_upload_parts_refuse_external_unreadable_oversized_and_unsupported_inputs() {
        let mut files = Files::new();
        let root = crate::ensure_uploads_dir().unwrap();
        let outside = files.add(&crate::state_dir().unwrap(), "png", b"\x89PNG\r\n\x1a\n");
        let empty = files.add(&root, "txt", b"");
        let oversized_video = files.add(&root, "mp4", b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00");
        std::fs::OpenOptions::new()
            .write(true)
            .open(&oversized_video)
            .unwrap()
            .set_len(MAX_VIDEO_UPLOAD_BYTES as u64 + 1)
            .unwrap();
        for bad in [
            outside.clone(),
            empty,
            oversized_video,
            "https://example.test/x.png".into(),
            "data:image/png;base64,eA==".into(),
            format!("file://{outside}"),
            "relative.png".into(),
        ] {
            assert!(matches!(
                upload_input("inspect", &[bad], &root),
                Err(AgentError::InvalidRequest(_))
            ));
        }
        assert!(upload_input(
            "inspect",
            &vec![outside.clone(); MAX_ATTACHMENTS + 1],
            &root
        )
        .is_err());
        #[cfg(unix)]
        {
            let link = root.join(format!("{}.png", uuid::Uuid::new_v4()));
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            files.0.push(link.clone());
            assert!(upload_input("inspect", &[link.to_str().unwrap().into()], &root).is_err());
        }

        // HEIC, non-matching image extension, MP4 video, and >25 MiB PNG fall back cleanly to host paths.
        let heic = files.add(&root, "heic", b"\x00\x00\x00\x18ftypheic\x00\x00\x00\x00");
        let mismatched = files.add(&root, "png", b"this is not an image");
        let mp4 = files.add(
            &root,
            "mp4",
            b"\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00mp42isom",
        );
        let large_png = files.add(&root, "png", b"\x89PNG\r\n\x1a\n");
        std::fs::OpenOptions::new()
            .write(true)
            .open(&large_png)
            .unwrap()
            .set_len(MAX_UPLOAD_BYTES as u64 + 1)
            .unwrap();
        let prepared = upload_parts(
            "inspect",
            &[
                heic.clone(),
                mismatched.clone(),
                mp4.clone(),
                large_png.clone(),
            ],
            &root,
        )
        .unwrap();
        assert_eq!(prepared.input.len(), 1);
        let prompt_text = prepared.input[0]["text"].as_str().unwrap();
        for p in [&heic, &mismatched, &mp4, &large_png] {
            assert!(prompt_text.contains(p), "{prompt_text}");
        }
        assert_eq!(prepared.files[0]["mime"], "image/heic");
        assert!(prepared.files[1].get("mime").is_none());
        assert_eq!(prepared.files[2]["mime"], "video/mp4");
        assert_eq!(prepared.files[3]["mime"], "image/png");
    }

    #[tokio::test]
    async fn codex_bad_upload_fails_before_any_session_read_resume_or_turn() {
        let mut files = Files::new();
        let root = crate::ensure_uploads_dir().unwrap();
        let bad = files.add(&root, "txt", b"");
        let mut fixture = Fixture::new(|_| panic!("invalid upload must not cause an RPC")).await;
        fixture.ready().await;
        let driver = CodexDriver::new(fixture.client.clone());
        for delivery in [None, Some("steer")] {
            assert!(matches!(
                driver
                    .send_prompt(
                        "historical",
                        "inspect",
                        std::slice::from_ref(&bad),
                        delivery
                    )
                    .await,
                Err(AgentError::InvalidRequest(_))
            ));
        }
    }

    #[tokio::test]
    async fn codex_prompt_service_sends_native_images_in_start_and_steer() {
        let mut files = Files::new();
        let root = crate::ensure_uploads_dir().unwrap();
        let path = files.add(&root, "webp", b"RIFF\x24\x00\x00\x00WEBPVP8 ");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let observed = seen.clone();
        let mut fixture = Fixture::new(move |r| match r["method"].as_str().unwrap() {
            "thread/start" | "thread/read" => json!({"thread":golden()["thread"]}),
            "turn/start" => {
                observed.lock().unwrap().push(r.clone());
                json!({"turn":{"id":"image-turn","status":"inProgress"}})
            }
            "turn/steer" => {
                observed.lock().unwrap().push(r.clone());
                json!({"turnId":"image-turn"})
            }
            other => panic!("unexpected image-input RPC {other}"),
        })
        .await;
        fixture.ready().await;
        let driver = Arc::new(CodexDriver::new(fixture.client.clone()));
        assert_eq!(driver.attachment_mode(), AttachmentMode::NativeUploads);
        let session = driver.create_session(None, None, None).await.unwrap();
        let service = PromptService::new(driver.clone());
        for bad in [
            "https://example.test/x.png",
            "data:image/png;base64,eA==",
            "/synthetic/not-uploaded.png",
        ] {
            assert!(service
                .send_prompt(&session.asid, "inspect", &[bad.into()], None)
                .await
                .is_err());
        }
        assert!(seen.lock().unwrap().is_empty());
        service
            .send_prompt(&session.asid, "inspect", std::slice::from_ref(&path), None)
            .await
            .unwrap();
        service
            .send_prompt(
                &session.asid,
                "",
                std::slice::from_ref(&path),
                Some("steer"),
            )
            .await
            .unwrap();
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(
            seen[0]["params"]["input"],
            json!([
                {"type":"text","text":"inspect","text_elements":[]}, {"type":"localImage","path":path}
            ])
        );
        assert_eq!(
            seen[1]["params"]["input"],
            json!([{"type":"localImage","path":path}])
        );
        assert_eq!(seen[1]["params"]["expectedTurnId"], "image-turn");
        assert_eq!(
            session.asid,
            AgentSessionId(golden()["thread"]["id"].as_str().unwrap().into())
        );
    }
}
