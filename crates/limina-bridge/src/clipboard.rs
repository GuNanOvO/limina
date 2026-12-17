//! Opt-in Wayland clipboard backend for the bridge.
//! The module speaks `ext_data_control_manager_v1` when the compositor has it
//! and falls back to `zwlr_data_control_manager_v1`. It owns a dedicated
//! Wayland connection and event loop so the layer-shell edge loop keeps its
//! state untouched.
//! Local selections are captured as text, PNG images, or `text/uri-list`
//! files and streamed to the daemon as chunked [`ClipboardMessage`]s. Remote
//! transfers are assembled in memory, hash-verified, and only then published
//! as a local data-control source. Sensitive password-manager offers are
//! destroyed before any data is read. Remote file transfers are written below
//! `$XDG_RUNTIME_DIR/limina/clipboard/<transfer-id>/` with flat, sanitized
//! names.

mod assembler;
mod protocol;
mod wayland;
mod worker;

pub use worker::Clipboard;

#[cfg(test)]
mod tests {
    use super::assembler::*;
    use super::protocol::*;
    use super::worker::*;
    use std::collections::HashSet;
    use std::fmt::Write as _;
    use std::fs::{self, File};
    use std::io::{self, Write as _};
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::os::unix::net::UnixStream;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use limina_proto::{
        CLIPBOARD_CHUNK_BYTES, CLIPBOARD_MAX_BYTES, ClipboardChunk, ClipboardFile, ClipboardKind,
        ClipboardMessage, ClipboardOffer, PeerId,
    };

    fn hex(bytes: &[u8]) -> String {
        let mut out = String::with_capacity(bytes.len() * 2);
        for byte in bytes {
            let _ = write!(out, "{byte:02x}");
        }
        out
    }

    fn text_offer(data: &[u8], id: [u8; 16]) -> (LocalPayload, Vec<ClipboardMessage>) {
        let payload = LocalPayload::text(data.to_vec()).expect("text payload");
        let messages = payload.messages(id, PeerId([0u8; 16]));
        (payload, messages)
    }

    fn offer_of(messages: &[ClipboardMessage]) -> ClipboardOffer {
        match &messages[0] {
            ClipboardMessage::Offer(offer) => offer.clone(),
            other => panic!("first message is not an offer: {other:?}"),
        }
    }

    fn uri_list(paths: &[PathBuf]) -> Vec<u8> {
        encode_uri_list(paths).expect("paths encode")
    }

    #[test]
    fn sensitive_mime_variants_are_rejected() {
        for sensitive in [
            "X-KDE-PasswordManagerHint",
            " x-kde-passwordmanagerhint ",
            "X-KDE-PasswordManagerHint;charset=utf-8",
            "application/x-kde-passwordmanagerhint",
            "Application/X-Kde-PasswordManagerHint;version=1",
            "text/plain;x-kde-passwordmanagerhint",
        ] {
            let mimes = vec!["text/plain".to_owned(), sensitive.to_owned()];
            assert_eq!(
                inspect_offer(&mimes),
                OfferInspection::Sensitive,
                "mime {sensitive:?}"
            );
        }
        // Position in the offered list does not matter.
        let mimes = vec![
            "image/png".to_owned(),
            "text/plain".to_owned(),
            "x-kde-passwordmanagerhint;charset=utf-8".to_owned(),
        ];
        assert_eq!(inspect_offer(&mimes), OfferInspection::Sensitive);
    }

    #[test]
    fn ordinary_mimes_are_not_sensitive() {
        for mime in [
            "text/plain",
            "text/plain;charset=utf-8",
            "UTF8_STRING",
            "image/png",
            "text/uri-list",
            "x-kde-passwordmanagerhints",
        ] {
            assert!(!mime_is_sensitive(mime), "mime {mime:?}");
        }
        let offer = ClipboardOffer {
            transfer_id: [1; 16],
            origin: PeerId([0; 16]),
            kind: ClipboardKind::Text,
            mime: "text/plain".to_owned(),
            mimes: vec!["text/uri-list".to_owned(), "UTF8_STRING".to_owned()],
            total: 0,
            sha256: [0; 32],
            files: Vec::new(),
        };
        assert!(!offer_is_sensitive(&offer));
    }

    #[test]
    fn offer_inspection_prefers_files_then_text_then_image() {
        assert_eq!(
            inspect_offer(&[
                "text/plain".to_owned(),
                "text/uri-list".to_owned(),
                "image/png".to_owned(),
            ]),
            OfferInspection::Read {
                target: OfferTarget::Files,
                mime: "text/uri-list".to_owned(),
            }
        );
        assert_eq!(
            inspect_offer(&["text/plain".to_owned(), "UTF8_STRING".to_owned()]),
            OfferInspection::Read {
                target: OfferTarget::Text,
                mime: "UTF8_STRING".to_owned(),
            }
        );
        assert_eq!(
            inspect_offer(&[
                "text/plain;charset=iso-8859-1".to_owned(),
                "text/plain;charset=utf-8".to_owned(),
            ]),
            OfferInspection::Read {
                target: OfferTarget::Text,
                mime: "text/plain;charset=utf-8".to_owned(),
            }
        );
        assert_eq!(
            inspect_offer(&["image/png".to_owned()]),
            OfferInspection::Read {
                target: OfferTarget::Image,
                mime: "image/png".to_owned(),
            }
        );
        assert_eq!(inspect_offer(&[]), OfferInspection::Unsupported);
        assert_eq!(
            inspect_offer(&["text/html".to_owned(), "application/pdf".to_owned()]),
            OfferInspection::Unsupported
        );
    }

    #[test]
    fn payload_chunks_respect_the_size_cap() {
        assert_eq!(
            LocalPayload::text(vec![0; CLIPBOARD_MAX_BYTES + 1]).unwrap_err(),
            PayloadError::TooLarge
        );
        assert_eq!(
            LocalPayload::image(vec![0; CLIPBOARD_MAX_BYTES + 1]).unwrap_err(),
            PayloadError::TooLarge
        );

        let id = [9u8; 16];
        let (payload, messages) = text_offer(&vec![0u8; CLIPBOARD_MAX_BYTES], id);
        let offer = offer_of(&messages);
        assert_eq!(offer.total as usize, CLIPBOARD_MAX_BYTES);
        assert_eq!(offer.sha256, payload.sha256());
        let mut expected_offset = 0usize;
        let mut chunks = 0usize;
        for message in &messages[1..messages.len() - 1] {
            match message {
                ClipboardMessage::Chunk(chunk) => {
                    assert_eq!(chunk.transfer_id, id);
                    assert_eq!(chunk.offset as usize, expected_offset);
                    assert!(!chunk.data.is_empty());
                    assert!(chunk.data.len() <= CLIPBOARD_CHUNK_BYTES);
                    expected_offset += chunk.data.len();
                    chunks += 1;
                }
                other => panic!("unexpected message: {other:?}"),
            }
        }
        assert_eq!(expected_offset, CLIPBOARD_MAX_BYTES);
        assert_eq!(chunks, CLIPBOARD_MAX_BYTES.div_ceil(CLIPBOARD_CHUNK_BYTES));
        assert!(matches!(
            messages.last(),
            Some(ClipboardMessage::Complete { .. })
        ));
        assert!(messages.iter().all(ClipboardMessage::validate));
    }

    #[test]
    fn empty_and_threshold_payloads_build_valid_messages() {
        let empty = LocalPayload::text(Vec::new()).expect("empty text");
        let messages = empty.messages([2; 16], PeerId([0; 16]));
        assert_eq!(messages.len(), 2);
        assert!(matches!(messages[0], ClipboardMessage::Offer(_)));
        assert!(matches!(messages[1], ClipboardMessage::Complete { .. }));
        assert!(messages.iter().all(ClipboardMessage::validate));

        let (_, messages) = text_offer(&vec![7u8; CLIPBOARD_CHUNK_BYTES], [3; 16]);
        assert_eq!(messages.len(), 3);
        assert!(
            matches!(&messages[1], ClipboardMessage::Chunk(chunk) if chunk.data.len() == CLIPBOARD_CHUNK_BYTES)
        );
    }

    #[test]
    fn file_payloads_sum_sizes_and_reject_unsafe_names() {
        let files = vec![
            ("alpha.txt".to_owned(), b"alpha".to_vec()),
            ("beta.txt".to_owned(), b"beta".to_vec()),
        ];
        let payload = LocalPayload::files(files).expect("files payload");
        assert_eq!(payload.data, b"alphabeta");
        assert_eq!(payload.files.len(), 2);
        let messages = payload.messages([4; 16], PeerId([0; 16]));
        let offer = offer_of(&messages);
        assert_eq!(offer.kind, ClipboardKind::Files);
        assert_eq!(offer.total, 9);
        assert_eq!(offer.files, payload.files);

        for name in [
            "../../.ssh/authorized_keys",
            "/etc/passwd",
            "a/b",
            "a\\b",
            "..",
            ".",
            "",
            "nul\0byte",
            "line\nbreak",
        ] {
            let result = LocalPayload::files(vec![(name.to_owned(), vec![1])]);
            assert!(result.is_err(), "accepted unsafe name {name:?}");
        }
        assert_eq!(
            LocalPayload::files(Vec::new()).unwrap_err(),
            PayloadError::EmptyFileList
        );
        assert_eq!(
            LocalPayload::files(vec![
                ("same.txt".to_owned(), b"a".to_vec()),
                ("same.txt".to_owned(), b"b".to_vec()),
            ])
            .unwrap_err(),
            PayloadError::DuplicateName
        );
        assert_eq!(
            LocalPayload::files(vec![("huge".to_owned(), vec![0; CLIPBOARD_MAX_BYTES + 1])])
                .unwrap_err(),
            PayloadError::TooLarge
        );
        let too_many: Vec<(String, Vec<u8>)> = (0..MAX_CLIPBOARD_FILES + 1)
            .map(|index| (format!("file-{index}.txt"), Vec::new()))
            .collect();
        assert_eq!(
            LocalPayload::files(too_many).unwrap_err(),
            PayloadError::TooManyFiles
        );
    }

    #[test]
    fn sha256_matches_the_known_vector() {
        assert_eq!(
            hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_ne!(sha256(b"one"), sha256(b"two"));
    }

    #[test]
    fn hash_latch_dedupes_recent_payloads_within_ttl() {
        let mut latch = HashLatch::default();
        let now = std::time::Instant::now();
        assert!(!latch.contains_at([1; 32], now));
        latch.mark_at([1; 32], now);
        assert!(latch.contains_at([1; 32], now));
        latch.mark_at([2; 32], now + Duration::from_millis(1));
        assert!(latch.contains_at([2; 32], now + Duration::from_millis(2)));
        // An intervening distinct copy must not displace the earlier hash
        // while it is still inside the echo TTL.
        assert!(latch.contains_at([1; 32], now + Duration::from_millis(2)));
        // A deliberate later re-copy after the echo window is not suppressed.
        assert!(!latch.contains_at(
            [1; 32],
            now + limina_proto::CLIPBOARD_ECHO_TTL + Duration::from_millis(1)
        ));
        // The recent-hash window is bounded, so the oldest hash is evicted
        // once the capacity is exceeded.
        let mut latch = HashLatch::default();
        let base = std::time::Instant::now();
        latch.mark_at([1; 32], base);
        for index in 0..17u8 {
            latch.mark_at(
                [10 + index; 32],
                base + Duration::from_millis(u64::from(index)),
            );
        }
        assert!(!latch.contains_at([1; 32], base + Duration::from_millis(30)));
        // Transfer ids are deduped in a bounded window instead.
        let mut ids = Recent::new(2);
        ids.mark([1; 16]);
        ids.mark([2; 16]);
        ids.mark([3; 16]);
        assert!(!ids.contains([1; 16]));
        assert!(ids.contains([2; 16]));
        assert!(ids.contains([3; 16]));
    }

    #[test]
    fn local_frame_matches_the_daemon_command_schema() {
        use limina_ipc::Command;

        let payload = LocalPayload::text(b"wire format".to_vec()).expect("payload");
        let message = payload.messages([0x21; 16], PeerId([0; 16]))[0].clone();
        let frame = local_frame(&message).expect("frame");
        assert_eq!(frame.last(), Some(&b'\n'));
        let command: Command =
            serde_json::from_slice(&frame[..frame.len() - 1]).expect("daemon parses command");
        match command {
            Command::ClipboardLocal { message: decoded } => assert_eq!(decoded, message),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn control_line_preserves_partial_reads_across_timeouts() {
        let (mut reader, mut writer) = UnixStream::pair().expect("socketpair");
        reader
            .set_read_timeout(Some(Duration::from_millis(50)))
            .expect("timeout");
        let mut pending = Vec::new();
        writer.write_all(b"{\"ok\":true").expect("partial write");
        let err = read_control_line(&mut reader, &mut pending, 1024).expect_err("times out");
        assert!(is_timeout(&err), "unexpected error: {err}");
        writer.write_all(b",\"message\":\"fine\"}\n").expect("rest");
        let line = read_control_line(&mut reader, &mut pending, 1024)
            .expect("line")
            .expect("not eof");
        assert_eq!(line, b"{\"ok\":true,\"message\":\"fine\"}");

        let (mut reader, mut writer) = UnixStream::pair().expect("socketpair");
        writer.write_all(b"partial").expect("partial write");
        drop(writer);
        let line = read_control_line(&mut reader, &mut pending, 1024)
            .expect("eof line")
            .expect("partial line at eof");
        assert_eq!(line, b"partial");

        let (mut reader, mut writer) = UnixStream::pair().expect("socketpair");
        writer.write_all(&[b'a'; 100]).expect("long line");
        writer.write_all(b"\n").expect("newline");
        let err = read_control_line(&mut reader, &mut pending, 10).expect_err("too long");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn file_name_sanitizer_accepts_plain_names_only() {
        for name in [
            "../../.ssh/authorized_keys",
            "/etc/passwd",
            "dir/file",
            "dir\\file",
            "..",
            ".",
            "",
            "nul\0byte",
            "tab\tname",
        ] {
            assert!(
                sanitize_file_name(name).is_err(),
                "accepted unsafe name {name:?}"
            );
        }
        for name in ["notes.txt", ".hidden", "a b.txt", "résumé.pdf", "..."] {
            assert_eq!(sanitize_file_name(name), Ok(name), "name {name:?}");
        }
        assert_eq!(
            sanitize_file_name(&"a".repeat(255)),
            Ok("a".repeat(255).as_str())
        );
        assert_eq!(
            sanitize_file_name(&"a".repeat(256)),
            Err(NameError::TooLong)
        );
    }

    #[test]
    fn unique_file_names_get_stable_suffixes() {
        let mut used = HashSet::new();
        assert_eq!(unique_file_name("a.txt", &mut used), "a.txt");
        assert_eq!(unique_file_name("a.txt", &mut used), "a-1.txt");
        assert_eq!(unique_file_name("a.txt", &mut used), "a-2.txt");
        assert_eq!(unique_file_name(".hidden", &mut used), ".hidden");
        assert_eq!(unique_file_name(".hidden", &mut used), ".hidden-1");
        let long = "x".repeat(254);
        let first = unique_file_name(&long, &mut used);
        let second = unique_file_name(&long, &mut used);
        assert_ne!(first, second);
        assert!(second.len() <= 255);

        // Three maximum-length names with the same base must terminate and
        // remain distinct (truncation must not swallow the numeric suffix).
        let mut used = HashSet::new();
        let base = format!("{}.dat", "y".repeat(250));
        let names: Vec<String> = (0..3).map(|_| unique_file_name(&base, &mut used)).collect();
        assert_eq!(names[0], base);
        assert_ne!(names[1], names[2]);
        assert!(names.iter().all(|name| name.len() <= 255));

        let mut used = HashSet::new();
        let long_extension = format!("a.{}", "e".repeat(253));
        let names: Vec<String> = (0..3)
            .map(|_| unique_file_name(&long_extension, &mut used))
            .collect();
        assert_eq!(names[0], long_extension);
        assert_ne!(names[1], names[2]);
        assert!(names.iter().all(|name| name.len() <= 255));
    }

    #[test]
    fn symlink_escape_is_rejected_for_written_files() {
        let root = tempfile::tempdir().expect("root");
        let outside = tempfile::tempdir().expect("outside");
        let secret = outside.path().join("secret");
        fs::write(&secret, b"original").expect("secret");
        symlink(&secret, root.path().join("evil")).expect("symlink");

        let result = write_private_file(root.path(), "evil", b"overwritten");
        assert!(
            matches!(result, Err(FileWriteError::AlreadyExists)),
            "symlink target was followed: {result:?}"
        );
        assert_eq!(fs::read(&secret).expect("secret intact"), b"original");

        let path = write_private_file(root.path(), "safe.txt", b"contents").expect("write");
        assert_eq!(fs::read(&path).expect("read back"), b"contents");
        let mode = fs::metadata(&path).expect("metadata").permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(write_private_file(root.path(), "../escape", b"x").is_err());
    }

    #[test]
    fn received_files_are_written_below_the_transfer_directory() {
        let root = tempfile::tempdir().expect("root");
        let payload = LocalPayload::files(vec![
            ("alpha.txt".to_owned(), b"alpha".to_vec()),
            ("beta.bin".to_owned(), vec![0, 1, 2, 3]),
        ])
        .expect("payload");
        let id = [0xabu8; 16];
        let offer = offer_of(&payload.messages(id, PeerId([0; 16])));

        let paths = write_received_files(root.path(), &offer, &payload.data).expect("write");
        assert_eq!(paths.len(), 2);
        assert_eq!(
            paths[0].parent(),
            Some(root.path().join(hex_id(id)).as_path())
        );
        assert_eq!(fs::read(&paths[0]).expect("read alpha"), b"alpha");
        assert_eq!(fs::read(&paths[1]).expect("read beta"), &[0, 1, 2, 3]);
        let dir_mode = fs::metadata(root.path().join(hex_id(id)))
            .expect("dir metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);

        // A second apply for the same transfer id must not overwrite.
        let result = write_received_files(root.path(), &offer, &payload.data);
        assert!(matches!(result, Err(FileWriteError::AlreadyExists)));
        assert_eq!(fs::read(&paths[0]).expect("read alpha"), b"alpha");
    }

    #[test]
    fn file_slices_require_contiguous_sizes() {
        let files = vec![
            ClipboardFile {
                name: "a".to_owned(),
                size: 2,
            },
            ClipboardFile {
                name: "b".to_owned(),
                size: 2,
            },
        ];
        assert_eq!(
            file_slices(b"abcd", &files).expect("slices"),
            vec![("a", &b"ab"[..]), ("b", &b"cd"[..])]
        );
        assert!(file_slices(b"abc", &files).is_err());
        let oversized = vec![
            ClipboardFile {
                name: "a".to_owned(),
                size: 2,
            },
            ClipboardFile {
                name: "b".to_owned(),
                size: u64::MAX,
            },
        ];
        assert!(file_slices(b"abcd", &oversized).is_err());
    }

    #[test]
    fn uri_list_parsing_accepts_local_files_and_rejects_remote_paths() {
        let parsed = parse_uri_list(
            b"file:///tmp/a.txt\r\n# comment\n\nfile://localhost/tmp/b.txt\nfile:///tmp/a%20b.txt\n",
        )
        .expect("uri-list parses");
        assert_eq!(
            parsed,
            vec![
                PathBuf::from("/tmp/a.txt"),
                PathBuf::from("/tmp/b.txt"),
                PathBuf::from("/tmp/a b.txt"),
            ]
        );
        assert!(parse_uri_list(b"").expect("empty list is fine").is_empty());

        for bad in [
            "http://example.com/a",
            "file://remotehost/tmp/a",
            "file://relative",
            "file:///tmp/%",
            "file:///tmp/%2",
            "file:///tmp/%2g",
            "file:///tmp/a%00b",
            "file:///tmp/a#fragment",
            "file:///tmp/a?query",
        ] {
            assert!(
                parse_uri_list(bad.as_bytes()).is_err(),
                "accepted bad uri {bad:?}"
            );
        }
        assert!(parse_uri_list(b"file:///tmp/\xff").is_err());
    }

    #[test]
    fn uri_list_encoding_round_trips_special_names() {
        let paths = vec![
            PathBuf::from("/tmp/a b.txt"),
            PathBuf::from("/tmp/résumé#1?.txt"),
            PathBuf::from("/tmp/percent%name"),
        ];
        let encoded = encode_uri_list(&paths).expect("encode");
        assert_eq!(parse_uri_list(&encoded).expect("decode"), paths);
        assert!(encode_uri_list(&[]).is_err());
        assert!(encode_uri_list(&[PathBuf::from("relative")]).is_err());
    }

    #[test]
    fn local_uri_list_reads_only_regular_files_without_traversal() {
        let dir = tempfile::tempdir().expect("dir");
        fs::write(dir.path().join("alpha.txt"), b"alpha").expect("alpha");
        fs::write(dir.path().join("beta.txt"), b"beta").expect("beta");
        fs::create_dir(dir.path().join("nested")).expect("nested");
        fs::write(dir.path().join("nested/gamma.txt"), b"gamma").expect("gamma");
        let outside = tempfile::tempdir().expect("outside");
        fs::write(outside.path().join("secret"), b"secret").expect("secret");
        symlink(outside.path().join("secret"), dir.path().join("link")).expect("symlink");

        let paths = vec![
            dir.path().join("alpha.txt"),
            dir.path().join("beta.txt"),
            dir.path().join("alpha.txt"),
            dir.path().join("link"),
            dir.path().join("nested"),
            dir.path().join("nested/../alpha.txt"),
            dir.path().join("missing.txt"),
            dir.path().join("nested/gamma.txt"),
        ];
        let local = collect_local_files(&uri_list(&paths)).expect("collect");
        let contents: Vec<(&str, &[u8])> = local
            .files
            .iter()
            .map(|file| (file.name.as_str(), file.data.as_slice()))
            .collect();
        assert_eq!(
            contents,
            vec![
                ("alpha.txt", &b"alpha"[..]),
                ("beta.txt", &b"beta"[..]),
                ("gamma.txt", &b"gamma"[..]),
            ]
        );
        assert!(local.skipped >= 5, "skipped {}", local.skipped);
    }

    #[test]
    fn local_uri_list_dedupes_colliding_basenames() {
        let dir = tempfile::tempdir().expect("dir");
        fs::create_dir(dir.path().join("one")).expect("one");
        fs::create_dir(dir.path().join("two")).expect("two");
        fs::write(dir.path().join("one/dup.txt"), b"one").expect("one file");
        fs::write(dir.path().join("two/dup.txt"), b"two").expect("two file");
        let paths = vec![
            dir.path().join("one/dup.txt"),
            dir.path().join("two/dup.txt"),
        ];
        let local = collect_local_files(&uri_list(&paths)).expect("collect");
        let names: Vec<&str> = local.files.iter().map(|file| file.name.as_str()).collect();
        assert_eq!(names, vec!["dup.txt", "dup-1.txt"]);
        assert_eq!(local.files[0].data, b"one");
        assert_eq!(local.files[1].data, b"two");
    }

    #[test]
    fn local_uri_list_enforces_the_total_cap() {
        let dir = tempfile::tempdir().expect("dir");
        let huge = dir.path().join("huge.bin");
        let file = File::create(&huge).expect("create");
        file.set_len((CLIPBOARD_MAX_BYTES + 1) as u64)
            .expect("sparse file");
        let result = collect_local_files(&uri_list(&[huge]));
        assert!(
            matches!(result, Err(LocalFileError::TooLarge)),
            "unexpected result: {result:?}"
        );
    }

    #[test]
    fn assembly_round_trips_verified_chunks() {
        let id = [5u8; 16];
        let payload = LocalPayload::text(b"hello clipboard".repeat(6_000)).expect("payload");
        let messages = payload.messages(id, PeerId([0; 16]));
        let mut assembler = Assembler::default();
        let now = Instant::now();
        assembler
            .begin(offer_of(&messages), now)
            .expect("begin transfer");
        for message in &messages[1..messages.len() - 1] {
            if let ClipboardMessage::Chunk(chunk) = message {
                assembler.push(chunk.clone(), now).expect("chunk");
            }
        }
        let ready = assembler.finish(id, now).expect("finish");
        assert_eq!(ready.data, payload.data);
        assert_eq!(ready.offer.sha256, payload.sha256());
    }

    #[test]
    fn slow_png_transfer_through_assembler_last_beyond_echo_window() {
        let id = [0x6a; 16];
        let mut png = Vec::with_capacity(40_000);
        png.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&1u32.to_be_bytes());
        png.extend_from_slice(&1u32.to_be_bytes());
        png.extend_from_slice(&[8, 6, 0, 0, 0]);
        png.extend_from_slice(&[0; 4]);
        png.resize(40_000, 0);
        let payload = LocalPayload::image(png.clone()).expect("png payload");
        let messages = payload.messages(id, PeerId([0; 16]));
        let mut assembler = Assembler::default();
        let start = Instant::now();
        assembler
            .begin(offer_of(&messages), start)
            .expect("begin png transfer");
        let later = start + Duration::from_secs(3);
        for message in &messages[1..messages.len() - 1] {
            if let ClipboardMessage::Chunk(chunk) = message {
                assembler
                    .push(chunk.clone(), later)
                    .expect("slow png chunk");
            }
        }
        let ready = assembler.finish(id, later).expect("slow png complete");
        assert_eq!(ready.offer.kind, ClipboardKind::Image);
        assert_eq!(ready.data, png);
        assert_eq!(ready.offer.sha256, payload.sha256());
        assert!(
            later.duration_since(start) > limina_proto::CLIPBOARD_ECHO_TTL,
            "slow path must exceed the echo window"
        );
    }

    #[test]
    fn assembly_rejects_tampered_payloads() {
        let id = [6u8; 16];
        let payload = LocalPayload::text(b"tamper me".to_vec()).expect("payload");
        let messages = payload.messages(id, PeerId([0; 16]));
        let mut assembler = Assembler::default();
        let now = Instant::now();
        assembler
            .begin(offer_of(&messages), now)
            .expect("begin transfer");
        if let ClipboardMessage::Chunk(mut chunk) = messages[1].clone() {
            chunk.data[0] ^= 0xff;
            assembler.push(chunk, now).expect("chunk");
        }
        assert_eq!(
            assembler.finish(id, now).unwrap_err(),
            AssemblyError::HashMismatch
        );
    }

    #[test]
    fn assembly_enforces_offsets_and_limits() {
        let id = [7u8; 16];
        let payload = LocalPayload::text(b"offset check".repeat(4_000)).expect("payload");
        let messages = payload.messages(id, PeerId([0; 16]));
        let offer = offer_of(&messages);
        let now = Instant::now();

        let mut assembler = Assembler::default();
        assembler.begin(offer.clone(), now).expect("begin");
        let second = match &messages[2] {
            ClipboardMessage::Chunk(chunk) => chunk.clone(),
            other => panic!("expected chunk: {other:?}"),
        };
        assert_eq!(
            assembler.push(second, now).unwrap_err(),
            AssemblyError::BadOffset
        );

        let mut assembler = Assembler::default();
        assembler.begin(offer.clone(), now).expect("begin");
        let oversized = ClipboardChunk {
            transfer_id: id,
            offset: 0,
            data: vec![0; CLIPBOARD_CHUNK_BYTES + 1],
        };
        assert_eq!(
            assembler.push(oversized, now).unwrap_err(),
            AssemblyError::TooLarge
        );

        let mut assembler = Assembler::default();
        assembler.begin(offer.clone(), now).expect("begin");
        assert_eq!(
            assembler.finish(id, now).unwrap_err(),
            AssemblyError::Incomplete
        );
        assert_eq!(
            assembler.finish(id, now).unwrap_err(),
            AssemblyError::Unknown
        );
        assert_eq!(
            assembler.finish([0xee; 16], now).unwrap_err(),
            AssemblyError::Unknown
        );
    }

    #[test]
    fn assembly_expires_idle_transfers() {
        let id = [8u8; 16];
        let payload = LocalPayload::text(b"timeout".to_vec()).expect("payload");
        let messages = payload.messages(id, PeerId([0; 16]));
        let offer = offer_of(&messages);
        let now = Instant::now();
        let late = now + TRANSFER_TTL + Duration::from_millis(1);

        let mut assembler = Assembler::default();
        assembler.begin(offer.clone(), now).expect("begin");
        assert_eq!(
            assembler.finish(id, late).unwrap_err(),
            AssemblyError::Expired
        );

        let mut assembler = Assembler::default();
        assembler.begin(offer, now).expect("begin");
        if let ClipboardMessage::Chunk(chunk) = messages[1].clone() {
            assert_eq!(
                assembler.push(chunk, late).unwrap_err(),
                AssemblyError::Expired
            );
        }

        let mut assembler = Assembler::default();
        assembler.begin(offer_of(&messages), now).expect("begin");
        assert_eq!(assembler.expire(now), Vec::<[u8; 16]>::new());
        assert_eq!(assembler.expire(late), vec![id]);
        assert!(assembler.finish(id, late).is_err());
    }

    #[test]
    fn assembly_rejects_invalid_sensitive_and_unsupported_offers() {
        let id = [9u8; 16];
        let payload = LocalPayload::text(b"offer policy".to_vec()).expect("payload");
        let messages = payload.messages(id, PeerId([0; 16]));
        let offer = offer_of(&messages);
        let now = Instant::now();

        let mut sensitive = offer.clone();
        sensitive.mimes.push("x-kde-passwordmanagerhint".to_owned());
        assert_eq!(
            Assembler::default().begin(sensitive, now).unwrap_err(),
            AssemblyError::Sensitive
        );

        let mut unsupported = offer.clone();
        unsupported.mime = "text/html".to_owned();
        assert_eq!(
            Assembler::default().begin(unsupported, now).unwrap_err(),
            AssemblyError::Unsupported
        );

        let mut invalid = offer.clone();
        invalid.mime.clear();
        assert_eq!(
            Assembler::default().begin(invalid, now).unwrap_err(),
            AssemblyError::InvalidOffer
        );

        let mut oversized = offer.clone();
        oversized.total = (CLIPBOARD_MAX_BYTES + 1) as u32;
        assert_eq!(
            Assembler::default().begin(oversized, now).unwrap_err(),
            AssemblyError::InvalidOffer
        );

        let mut files_mismatch = offer.clone();
        files_mismatch.kind = ClipboardKind::Files;
        files_mismatch.mime = URI_LIST_MIME.to_owned();
        files_mismatch.mimes = vec![URI_LIST_MIME.to_owned()];
        files_mismatch.files = vec![ClipboardFile {
            name: "a.txt".to_owned(),
            size: 99,
        }];
        assert_eq!(
            Assembler::default().begin(files_mismatch, now).unwrap_err(),
            AssemblyError::Unsupported
        );
    }

    #[test]
    fn assembly_enforces_duplicate_and_capacity_limits() {
        let payload = LocalPayload::text(b"capacity".to_vec()).expect("payload");
        let now = Instant::now();
        let mut assembler = Assembler::default();
        for index in 0..MAX_PENDING_TRANSFERS {
            let mut offer = offer_of(&payload.messages([index as u8; 16], PeerId([0; 16])));
            offer.sha256 = [index as u8; 32];
            assembler.begin(offer, now).expect("begin");
        }
        let mut extra = offer_of(&payload.messages([0x77; 16], PeerId([0; 16])));
        extra.sha256 = [0x77; 32];
        assert_eq!(
            assembler.begin(extra, now).unwrap_err(),
            AssemblyError::Capacity
        );

        let mut assembler = Assembler::default();
        let offer = offer_of(&payload.messages([0x11; 16], PeerId([0; 16])));
        assembler.begin(offer.clone(), now).expect("begin");
        assert_eq!(
            assembler.begin(offer, now).unwrap_err(),
            AssemblyError::Duplicate
        );
    }

    #[test]
    fn received_file_offer_requires_safe_names_and_exact_total() {
        let offer = ClipboardOffer {
            transfer_id: [0x12; 16],
            origin: PeerId([0; 16]),
            kind: ClipboardKind::Files,
            mime: URI_LIST_MIME.to_owned(),
            mimes: vec![URI_LIST_MIME.to_owned()],
            total: 4,
            sha256: sha256(b"data"),
            files: vec![ClipboardFile {
                name: "safe.txt".to_owned(),
                size: 4,
            }],
        };
        assert!(remote_offer_supported(&offer));

        let mut traversal = offer.clone();
        traversal.files[0].name = "../../.ssh/authorized_keys".to_owned();
        assert!(!remote_offer_supported(&traversal));

        let mut mismatch = offer.clone();
        mismatch.total = 5;
        assert!(!remote_offer_supported(&mismatch));

        let mut empty = offer;
        empty.files.clear();
        assert!(!remote_offer_supported(&empty));
    }

    #[test]
    fn received_transfer_directories_are_pruned() {
        let root = tempfile::tempdir().expect("tempdir");
        for index in 0..(MAX_RECEIVED_DIRS + 2) {
            let dir = root.path().join(format!("{index:032x}"));
            fs::create_dir(&dir).expect("dir");
            fs::write(dir.join("file.bin"), vec![7u8; 1024]).expect("file");
        }
        prune_received_dirs(root.path()).expect("prune");
        let count = fs::read_dir(root.path()).expect("read").count();
        assert!(count < MAX_RECEIVED_DIRS + 2, "old transfer dirs were kept");
    }
}
