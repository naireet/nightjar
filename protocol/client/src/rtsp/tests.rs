//! Unit tests for the RTSP handshake state machine, extensions, encrypted framing and helpers.

mod dolby_ss;
mod packed;

use super::transport::{rtsp_iv, ENCRYPTED_HEADER, ENCRYPTED_RTSP_BIT};
use super::*;
use crate::sdp::*;
use ring::aead;

const DESCRIBE: &str = "a=x-ss-general.featureFlags:3\r\na=x-ss-general.encryptionSupported:15\r\n\
    a=x-ss-general.encryptionRequested:9\r\na=x-rl-control:0x5530,0x5536\r\nsprop-parameter-sets=AAAAAU\r\n\
    a=fmtp:97 surround-params=21101\r\na=fmtp:97 surround-params=642014235\r\na=x-nv-video[0].refPicInvalidation:1\r\n\
    m=audio 48012 RTP/AVP 96\r\na=rtpmap:96 opus/48000/1\r\n";

fn params(session_url: Option<&str>) -> HandshakeParams {
    HandshakeParams {
        address: "192.168.1.20".parse().unwrap(),
        app_version: "7.1.431.-1".into(),
        server_codec_mode_support: SCM_H264 | SCM_HEVC | SCM_HEVC_MAIN10,
        rtsp_session_url: session_url.map(Into::into),
        config: StreamConfig {
            supported_video_formats: VIDEO_FORMAT_H264
                | VIDEO_FORMAT_H265
                | VIDEO_FORMAT_H265_MAIN10,
            packet_size: 1400,
            height: 1081,
            encryption_flags: ENCFLG_ALL,
            microphone: true,
            remote_input_aes_key: [7; 16],
            video_capabilities: CAPABILITY_REFERENCE_FRAME_INVALIDATION_HEVC,
            ..Default::default()
        },
    }
}

fn ok(cseq: u32, headers: &str, body: &str) -> Vec<u8> {
    let length = if body.is_empty() {
        String::new()
    } else {
        format!("Content-Length: {}\r\n", body.len())
    };
    format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\n{headers}{length}\r\n{body}").into_bytes()
}

/// Runs a handshake against scripted responses; returns the requests sent.
fn run(handshake: &mut Handshake, respond: impl Fn(&str, &str) -> Vec<u8>) -> Vec<String> {
    let mut sent = Vec::new();
    while let Some(request) = handshake.next_plain_request().unwrap() {
        let text = String::from_utf8(request.serialize()).unwrap();
        let raw = respond(&request.method, &request.target);
        // Echo the request's CSeq when the stub emitted placeholder `CSeq: 1`, matching RFC 2326.
        let cseq = request
            .options
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("CSeq"))
            .map(|(_, v)| v.as_str())
            .unwrap_or("1");
        let patched = String::from_utf8(raw)
            .map(|s| s.replacen("CSeq: 1\r\n", &format!("CSeq: {cseq}\r\n"), 1).into_bytes())
            .unwrap_or_else(|e| e.into_bytes());
        let response = parse_response(&patched).unwrap();
        handshake.handle_plain_response(&response).unwrap();
        sent.push(text);
    }
    sent
}

fn sunshine_host(method: &str, target: &str) -> Vec<u8> {
    match (method, target) {
        ("DESCRIBE", _) => ok(2, "", DESCRIBE),
        ("SETUP", t) if t.contains("audio") => ok(
            3,
            "Session: DEADBEEFCAFE;timeout = 90\r\nTransport: server_port=48100\r\nX-SS-Ping-Payload: AAAABBBBCCCCDDDD\r\n",
            "",
        ),
        ("SETUP", t) if t.contains("video") => ok(4, "Transport: server_port=48098\r\nX-SS-Ping-Payload: short\r\n", ""),
        ("SETUP", t) if t.contains("control") => ok(5, "Transport: server_port=48099\r\nX-SS-Connect-Data: 0x10\r\n", ""),
        ("SETUP", t) if t.contains("mic") => ok(6, "Transport: unicast\r\n", ""),
        _ => ok(1, "", ""),
    }
}

#[test]
fn full_handshake_with_a_sunshine_family_host() {
    let mut handshake = Handshake::new(params(Some("rtsp://192.168.1.20:48010"))).unwrap();
    assert_eq!(handshake.rtsp_port(), 48010);
    assert!(!handshake.encrypted());
    let sent = run(&mut handshake, sunshine_host);
    let firsts: Vec<&str> = sent.iter().map(|r| r.lines().next().unwrap()).collect();
    assert_eq!(
        firsts,
        [
            "OPTIONS rtsp://192.168.1.20:48010 RTSP/1.0",
            "DESCRIBE rtsp://192.168.1.20:48010 RTSP/1.0",
            "SETUP streamid=audio/0/0 RTSP/1.0",
            "SETUP streamid=video/0/0 RTSP/1.0",
            "SETUP streamid=control/13/0 RTSP/1.0",
            "SETUP streamid=mic/0/0 RTSP/1.0",
            "ANNOUNCE streamid=control/13/0 RTSP/1.0",
            "PLAY / RTSP/1.0",
        ]
    );
    assert_eq!(
        sent[0],
        "OPTIONS rtsp://192.168.1.20:48010 RTSP/1.0\r\nCSeq: 1\r\nX-GS-ClientVersion: 14\r\nHost: 192.168.1.20\r\n\r\n"
    );
    assert_eq!(
        sent[1],
        "DESCRIBE rtsp://192.168.1.20:48010 RTSP/1.0\r\nCSeq: 2\r\nX-GS-ClientVersion: 14\r\nHost: 192.168.1.20\r\n\
         Accept: application/sdp\r\nIf-Modified-Since: Thu, 01 Jan 1970 00:00:00 GMT\r\n\r\n"
    );
    assert_eq!(
        sent[2],
        "SETUP streamid=audio/0/0 RTSP/1.0\r\nCSeq: 3\r\nX-GS-ClientVersion: 14\r\nHost: 192.168.1.20\r\n\
         Transport: unicast;X-GS-ClientPort=50000-50001\r\nIf-Modified-Since: Thu, 01 Jan 1970 00:00:00 GMT\r\n\r\n"
    );
    assert!(
        sent[3].contains("\r\nHost: 192.168.1.20\r\nSession: DEADBEEFCAFE\r\nTransport: unicast;")
    );
    assert!(sent[7].ends_with(
        "CSeq: 8\r\nX-GS-ClientVersion: 14\r\nHost: 192.168.1.20\r\nSession: DEADBEEFCAFE\r\n\r\n"
    ));

    let outcome = handshake.finish().unwrap();
    let announce = &sent[6];
    let body = announce.split_once("\r\n\r\n").unwrap().1;
    assert_eq!(body, outcome.sdp);
    assert!(announce.contains(&format!(
        "Content-type: application/sdp\r\nContent-length: {}\r\n\r\n",
        body.len()
    )));
    assert_eq!(outcome.session_id, "DEADBEEFCAFE");
    assert_eq!(outcome.negotiated_video_format, VIDEO_FORMAT_H265_MAIN10);
    assert_eq!(
        (outcome.audio_port, outcome.video_port, outcome.control_port),
        (48100, 48098, 48099)
    );
    assert_eq!(
        outcome.mic_port, 48012,
        "the offer's port when SETUP names none"
    );
    assert_eq!(outcome.microphone, MicrophoneState::On);
    assert_eq!(outcome.audio_ping_payload, Some(*b"AAAABBBBCCCCDDDD"));
    assert_eq!(outcome.video_ping_payload, None);
    assert_eq!(outcome.control_connect_data, 16);
    assert_eq!(outcome.host_control_messages, [0x5530, 0x5536]);
    assert!(!outcome.host_roaming, "not advertised");
    assert_eq!(outcome.encryption_enabled, 15);
    assert!(outcome.audio_encryption_enabled);
    // 1400 rounds to 1392; encrypted video takes 32 more.
    assert_eq!(outcome.config.packet_size, 1360);
    assert_eq!(outcome.config.height, 1080);
    assert!(outcome.reference_frame_invalidation_enabled());
    assert!(outcome
        .sdp
        .contains("a=x-nv-video[0].clientViewportHt:1080 \r\n"));
    assert!(outcome
        .sdp
        .contains("a=x-ss-general.encryptionEnabled:15 \r\n"));
    assert!(outcome.sdp.contains("m=video 48098  \r\n"));
}

#[test]
fn a_jumbo_stream_announces_no_more_than_its_describe_offered() {
    // 1400 rounds to 1392; encrypted video takes 32 more. A jumbo request without an offer
    // streams stock packets.
    for (offer, requested, announced) in [
        (Some(8192), 8192, 8160),
        (Some(8160), 8192, 8128),
        (Some(1424), 8192, 1392),
        (None, 8192, 1360),
    ] {
        let mut p = params(None);
        p.config.packet_size = requested;
        let mut handshake = Handshake::new(p).unwrap();
        let body = match offer {
            Some(n) => format!("{DESCRIBE}a=x-rl-max-packet-size:{n}\r\n"),
            None => DESCRIBE.to_owned(),
        };
        let sent = run(&mut handshake, |method, target| match method {
            "DESCRIBE" => ok(2, "", &body),
            _ => sunshine_host(method, target),
        });
        let announce = sent.iter().find(|r| r.starts_with("ANNOUNCE")).unwrap();
        assert!(announce.contains(&format!("a=x-nv-video[0].packetSize:{announced} \r\n")), "{offer:?}: {announce}");
        assert_eq!(handshake.finish().unwrap().config.packet_size, announced, "{offer:?}");
    }
}

#[test]
fn the_roaming_advertisement_reaches_the_outcome() {
    let mut handshake = Handshake::new(params(None)).unwrap();
    run(&mut handshake, |method, target| {
        if method == "DESCRIBE" {
            let body = format!(
                "{DESCRIBE}{}\r\n",
                rubylight_protocol::roaming::SDP_ATTRIBUTE
            );
            ok(2, "", &body)
        } else {
            sunshine_host(method, target)
        }
    });
    assert!(handshake.finish().unwrap().host_roaming);
}

#[test]
fn the_announce_asks_for_the_passthrough_codec_both_sides_take() {
    use rubylight_protocol::audio_ext::{CODEC_AC3, CODEC_EAC3, CODEC_PCM};
    let announce_of = |passthrough: u8, offered: &str| {
        let mut p = params(None);
        p.config.audio = AudioConfiguration::SURROUND_51;
        p.config.audio_passthrough = passthrough;
        let mut handshake = Handshake::new(p).unwrap();
        let sent = run(&mut handshake, |method, target| {
            if method == "DESCRIBE" {
                ok(2, "", &format!("{DESCRIBE}{offered}"))
            } else {
                sunshine_host(method, target)
            }
        });
        let announce = sent.into_iter().find(|r| r.starts_with("ANNOUNCE")).unwrap();
        (announce, handshake.finish().unwrap().audio_codec)
    };
    let (announce, codec) = announce_of(CODEC_AC3 | CODEC_EAC3, "a=x-rl-audio.codecs:14\r\n");
    assert!(announce.contains("a=x-rl-audio.codec:8 \r\n"), "{announce}");
    assert_eq!(codec, CODEC_EAC3);
    let (announce, codec) = announce_of(CODEC_PCM | CODEC_AC3, "a=x-rl-audio.codecs:6\r\n");
    assert!(announce.contains("a=x-rl-audio.codec:2 \r\n"), "{announce}");
    assert_eq!(codec, CODEC_PCM);
    // Passthrough off, or a host that offers nothing: no key, Opus.
    for (passthrough, offered) in [(0, "a=x-rl-audio.codecs:14\r\n"), (CODEC_AC3, "")] {
        let (announce, codec) = announce_of(passthrough, offered);
        assert!(!announce.contains("x-rl-audio.codec"), "{announce}");
        assert_eq!(codec, 0);
    }
}

#[test]
fn the_asked_hdr_format_reaches_the_announce_and_the_outcome() {
    use rubylight_protocol::hdr::{DV_81, DV_84, HLG};
    // (asked, the DESCRIBE offer, what the ANNOUNCE carries)
    for (asked, offered, announced) in [
        (DV_81, Some(DV_81 | HLG), DV_81),
        (HLG, Some(15), HLG),
        // Not offered, or a host without the extension: stock HDR, no key.
        (DV_84, Some(DV_81 | HLG), 0),
        (DV_81, None, 0),
        (0, Some(15), 0),
    ] {
        let mut p = params(None);
        p.config.hdr_format = asked;
        let mut handshake = Handshake::new(p).unwrap();
        let sent = run(&mut handshake, |method, target| match (method, offered) {
            ("DESCRIBE", Some(bits)) => {
                ok(2, "", &format!("{DESCRIBE}a=x-rl-video.hdrFormats:{bits}\r\n"))
            }
            _ => sunshine_host(method, target),
        });
        let outcome = handshake.finish().unwrap();
        assert_eq!(outcome.negotiated_video_format, VIDEO_FORMAT_H265_MAIN10);
        assert_eq!(outcome.hdr_format, announced, "{asked} of {offered:?}");
        let line = format!("a=x-rl-video[0].hdrFormat:{announced} \r\n");
        assert_eq!(sent[6].contains(&line), announced != 0, "{asked} of {offered:?}");
        assert_eq!(outcome.sdp.contains("hdrFormat:"), announced != 0);
    }
}

/// nightjar#193: host 6.4.1 sends no RPUs on a full-range stream.
#[test]
fn a_dolby_vision_announce_is_limited_range_whatever_was_asked() {
    use crate::sdp::{COLOR_RANGE_FULL, COLOR_RANGE_LIMITED};
    use rubylight_protocol::hdr::{DV_81, DV_84, HLG, PQ};
    for (asked, range) in [
        (DV_81, COLOR_RANGE_LIMITED),
        (DV_84, COLOR_RANGE_LIMITED),
        (HLG, COLOR_RANGE_FULL),
        (PQ, COLOR_RANGE_FULL),
        (0, COLOR_RANGE_FULL),
    ] {
        let mut p = params(None);
        p.config.hdr_format = asked;
        p.config.color_range = COLOR_RANGE_FULL;
        let csc = (p.config.color_space << 1) | range;
        let mut handshake = Handshake::new(p).unwrap();
        run(&mut handshake, |method, target| match method {
            "DESCRIBE" => ok(2, "", &format!("{DESCRIBE}a=x-rl-video.hdrFormats:15\r\n")),
            _ => sunshine_host(method, target),
        });
        let outcome = handshake.finish().unwrap();
        assert_eq!(outcome.hdr_format, asked);
        assert_eq!(outcome.config.color_range, range, "{asked}");
        assert!(
            outcome.sdp.contains(&format!("encoderCscMode:{csc} ")),
            "{asked}: {}",
            outcome.sdp
        );
    }
}

#[test]
fn microphone_refusals_cost_only_the_microphone() {
    let mut handshake = Handshake::new(params(None)).unwrap();
    run(&mut handshake, |method, target| {
        if method == "SETUP" && target.contains("mic") {
            b"RTSP/1.0 404 Not Found\r\nCSeq: 6\r\n\r\n".to_vec()
        } else {
            sunshine_host(method, target)
        }
    });
    let outcome = handshake.finish().unwrap();
    assert_eq!(
        (outcome.microphone, outcome.mic_port),
        (MicrophoneState::Unavailable, 0)
    );
    assert_eq!(outcome.encryption_enabled, 7);

    // Without microphone encryption the host's offer is not taken.
    let mut handshake = Handshake::new(params(None)).unwrap();
    let sent = run(&mut handshake, |method, target| {
        if method == "DESCRIBE" {
            ok(
                2,
                "",
                &DESCRIBE.replace("encryptionSupported:15", "encryptionSupported:7"),
            )
        } else {
            sunshine_host(method, target)
        }
    });
    assert!(!sent.iter().any(|r| r.contains("streamid=mic")));
    assert_eq!(
        handshake.finish().unwrap().microphone,
        MicrophoneState::Unavailable
    );
}

#[test]
fn failures_report_the_request() {
    let mut handshake = Handshake::new(params(None)).unwrap();
    handshake.next_plain_request().unwrap();
    let refused = parse_response(b"RTSP/1.0 200 OK\r\nCSeq: 1\r\n\r\n").unwrap();
    handshake.handle_plain_response(&refused).unwrap();
    handshake.next_plain_request().unwrap();
    let refused = parse_response(b"RTSP/1.0 503 Busy\r\nCSeq: 2\r\n\r\n").unwrap();
    match handshake.handle_plain_response(&refused) {
        Err(RtspError::Status {
            request: "DESCRIBE",
            code: 503,
            ..
        }) => {}
        other => panic!("{other:?}"),
    }

    let mut handshake = Handshake::new(params(None)).unwrap();
    let result = (|| {
        while let Some(request) = handshake.next_plain_request()? {
            let response = if request.method == "SETUP" {
                ok(3, "Transport: server_port=1\r\n", "")
            } else {
                sunshine_host(&request.method, &request.target)
            };
            handshake.handle_plain_response(&parse_response(&response)?)?;
        }
        Ok::<_, RtspError>(())
    })();
    assert!(matches!(result, Err(RtspError::Malformed(m)) if m.contains("no session")));
}

#[test]
fn gamestream_before_3_22_is_rejected_upfront() {
    for version in ["7.1.430.0", "7.1.415.0", "7.1.400.0", "6.0.0.0", "4.0.0.0", "3.0.0.0"] {
        let mut p = params(None);
        p.app_version = version.into();
        assert!(
            matches!(Handshake::new(p), Err(RtspError::Unsupported(_))),
            "{version} must be rejected upfront"
        );
    }
    // Low bitrate fakes Host: 0.0.0.0 on GFE 3.22+.
    let mut p = params(None);
    p.app_version = "7.1.431.0".into();
    p.config.microphone = false;
    p.config.bitrate_kbps = 10000;
    let mut handshake = Handshake::new(p).unwrap();
    let sent = run(&mut handshake, sunshine_host);
    assert!(sent[0].starts_with("OPTIONS rtsp://0.0.0.0:48010 RTSP/1.0"));
    assert!(sent[0].contains("\r\nHost: 0.0.0.0\r\n"));
}

#[test]
fn encrypted_rtsp_round_trip_and_framing() {
    let mut handshake = Handshake::new(params(Some("rtspenc://192.168.1.20:48011"))).unwrap();
    assert!(handshake.encrypted());
    assert_eq!(handshake.rtsp_port(), 48011);
    let wire = handshake.next_request().unwrap().unwrap();
    let plain_len =
        (u32::from_be_bytes(wire[..4].try_into().unwrap()) & !ENCRYPTED_RTSP_BIT) as usize;
    assert_eq!(wire[0] & 0x80, 0x80);
    assert_eq!(u32::from_be_bytes(wire[4..8].try_into().unwrap()), 1);
    assert_eq!(wire.len(), ENCRYPTED_HEADER + plain_len);

    // The host's side: decrypt with 'C', answer with 'H'.
    let key = aead::LessSafeKey::new(aead::UnboundKey::new(&aead::AES_128_GCM, &[7; 16]).unwrap());
    let mut body = wire[24..].to_vec();
    body.extend_from_slice(&wire[8..24]);
    let request = key
        .open_in_place(rtsp_iv(1, b'C'), aead::Aad::empty(), &mut body)
        .unwrap();
    assert!(request.starts_with(b"OPTIONS rtspenc://192.168.1.20:48011 RTSP/1.0\r\nCSeq: 1\r\n"));

    let seal = |sequence: u32, plain: &[u8]| {
        let mut body = plain.to_vec();
        let tag = key
            .seal_in_place_separate_tag(rtsp_iv(sequence, b'H'), aead::Aad::empty(), &mut body)
            .unwrap();
        let mut out = (ENCRYPTED_RTSP_BIT | plain.len() as u32)
            .to_be_bytes()
            .to_vec();
        out.extend_from_slice(&sequence.to_be_bytes());
        out.extend_from_slice(tag.as_ref());
        out.extend_from_slice(&body);
        out
    };
    let response = seal(0, b"RTSP/1.0 200 OK\r\nCSeq: 1\r\n\r\n");
    let mut tampered = response.clone();
    *tampered.last_mut().unwrap() ^= 1;
    assert!(matches!(
        handshake.handle_response(&tampered),
        Err(RtspError::Encryption(_))
    ));

    let mut handshake = Handshake::new(params(Some("rtspenc://192.168.1.20:48011"))).unwrap();
    handshake.next_request().unwrap();
    handshake.handle_response(&response).unwrap();
    assert!(handshake.next_request().unwrap().unwrap()[4..8] == 2u32.to_be_bytes());
    let rl_describe = format!(
        "RTSP/1.0 200 OK\r\nCSeq: 2\r\nContent-Length: {}\r\n\r\n{DESCRIBE}",
        DESCRIBE.len()
    );
    // Replaying the OPTIONS encrypted sequence (0) for a Rubylight DESCRIBE must fail.
    assert!(matches!(
        handshake.handle_response(&seal(0, rl_describe.as_bytes())),
        Err(RtspError::Encryption(_))
    ));

    // After a valid Rubylight DESCRIBE, mismatched CSeq and replayed sequence on SETUP must fail.
    let mut handshake = Handshake::new(params(Some("rtspenc://192.168.1.20:48011"))).unwrap();
    handshake.next_request().unwrap();
    handshake.handle_response(&response).unwrap();
    handshake.next_request().unwrap();
    handshake
        .handle_response(&seal(1, rl_describe.as_bytes()))
        .unwrap();
    assert!(handshake.next_request().unwrap().unwrap()[4..8] == 3u32.to_be_bytes());
    assert!(matches!(
        handshake.handle_response(&seal(1, b"RTSP/1.0 200 OK\r\nCSeq: 3\r\nTransport: server_port=48000\r\nSession: ABC\r\n\r\n")),
        Err(RtspError::Encryption(_))
    ));
    assert!(matches!(
        handshake.handle_response(&seal(2, b"RTSP/1.0 200 OK\r\nCSeq: 1\r\nTransport: server_port=48000\r\nSession: ABC\r\n\r\n")),
        Err(RtspError::Malformed(_))
    ));
    let mut handshake = Handshake::new(params(Some("rtspenc://192.168.1.20:48011"))).unwrap();
    handshake.next_request().unwrap();
    assert!(
        handshake
            .handle_response(b"RTSP/1.0 200 OK\r\nCSeq: 1\r\n\r\n")
            .is_err(),
        "plain text is refused"
    );
}

#[test]
fn third_party_hosts_omitting_or_repeating_cseq_and_sequence_still_complete_handshake() {
    let third_party_describe = "a=x-ss-general.featureFlags:3\r\nsprop-parameter-sets=AAAAAU\r\n\
        a=fmtp:97 surround-params=21101\r\n";

    // Plaintext third-party host omitting CSeq and repeating CSeq: 1 across requests.
    let mut p = params(None);
    p.config.microphone = false;
    let mut handshake = Handshake::new(p).unwrap();
    while let Some(request) = handshake.next_plain_request().unwrap() {
        let resp = match (request.method.as_str(), request.target.as_str()) {
            ("OPTIONS", _) => b"RTSP/1.0 200 OK\r\n\r\n".to_vec(),
            ("DESCRIBE", _) => format!(
                "RTSP/1.0 200 OK\r\nCSeq: 1\r\nContent-Length: {}\r\n\r\n{third_party_describe}",
                third_party_describe.len()
            )
            .into_bytes(),
            ("SETUP", t) if t.contains("audio") => {
                ok(1, "Session: DEADBEEFCAFE\r\nTransport: server_port=48100\r\n", "")
            }
            ("SETUP", _) => ok(1, "Transport: server_port=48098\r\n", ""),
            _ => b"RTSP/1.0 200 OK\r\n\r\n".to_vec(),
        };
        handshake
            .handle_plain_response(&parse_response(&resp).unwrap())
            .unwrap();
    }
    handshake.finish().unwrap();

    // Encrypted third-party host repeating sequence 0 and CSeq: 1.
    let mut p = params(Some("rtspenc://192.168.1.20:48011"));
    p.config.microphone = false;
    let key = aead::LessSafeKey::new(aead::UnboundKey::new(&aead::AES_128_GCM, &[7; 16]).unwrap());
    let seal = |sequence: u32, plain: &[u8]| {
        let mut body = plain.to_vec();
        let tag = key
            .seal_in_place_separate_tag(rtsp_iv(sequence, b'H'), aead::Aad::empty(), &mut body)
            .unwrap();
        let mut out = (ENCRYPTED_RTSP_BIT | plain.len() as u32)
            .to_be_bytes()
            .to_vec();
        out.extend_from_slice(&sequence.to_be_bytes());
        out.extend_from_slice(tag.as_ref());
        out.extend_from_slice(&body);
        out
    };
    let mut handshake = Handshake::new(p).unwrap();
    while let Some(wire) = handshake.next_request().unwrap() {
        let req_seq = u32::from_be_bytes(wire[4..8].try_into().unwrap());
        let mut body = wire[24..].to_vec();
        body.extend_from_slice(&wire[8..24]);
        let plain = key
            .open_in_place(rtsp_iv(req_seq, b'C'), aead::Aad::empty(), &mut body)
            .unwrap();
        let line = std::str::from_utf8(plain).unwrap().lines().next().unwrap();
        let resp = if line.starts_with("DESCRIBE ") {
            format!(
                "RTSP/1.0 200 OK\r\nContent-Length: {}\r\n\r\n{third_party_describe}",
                third_party_describe.len()
            )
            .into_bytes()
        } else if line.starts_with("SETUP streamid=audio") {
            ok(1, "Session: DEADBEEFCAFE\r\nTransport: server_port=48100\r\n", "")
        } else if line.starts_with("SETUP ") {
            ok(1, "Transport: server_port=48098\r\n", "")
        } else {
            ok(1, "", "")
        };
        handshake.handle_response(&seal(0, &resp)).unwrap();
    }
    handshake.finish().unwrap();
}

#[test]
fn url_and_header_helpers() {
    assert_eq!(
        url_address("rtsp://192.168.1.2:48010").as_deref(),
        Some("192.168.1.2")
    );
    assert_eq!(
        url_address("rtspenc://[fe80::1]:48010").as_deref(),
        Some("[fe80::1]")
    );
    assert_eq!(url_address("rtsp://host").as_deref(), Some("host"));
    assert_eq!(url_address("no-scheme"), None);
    assert_eq!(
        rtsp_port_from_session_url(Some("rtsp://10.0.0.1:48011")),
        48011
    );
    assert_eq!(rtsp_port_from_session_url(Some("rtsp://10.0.0.1")), 48010);
    assert_eq!(rtsp_port_from_session_url(None), 48010);
    assert_eq!(parse_app_version("7.1.431.-1"), [7, 1, 431, -1]);
    assert_eq!(parse_app_version("7.1"), [7, 1, 0, 0]);
    assert_eq!(parse_app_version("3.20.3.70"), [3, 20, 3, 70]);
    let r = parse_response(
        b"RTSP/1.0 200 OK\r\nTransport: unicast;server_port=48000-48001;source=x\r\n\r\n",
    )
    .unwrap();
    assert_eq!(transport_port(&r), Some(48000));
    let r = parse_response(b"RTSP/1.0 200 OK\r\nTransport: server_port=0\r\n\r\n").unwrap();
    assert_eq!(transport_port(&r), None);
}

/// Runs a handshake against [`sunshine_host`] with `describe` as the DESCRIBE answer.
fn handshake_with(p: HandshakeParams, describe: String) -> RtspOutcome {
    let mut handshake = Handshake::new(p).unwrap();
    run(&mut handshake, |method, target| {
        if method == "DESCRIBE" {
            ok(2, "", &describe)
        } else {
            sunshine_host(method, target)
        }
    });
    handshake.finish().unwrap()
}

#[test]
fn foundation_fec_control_is_picked_from_the_host() {
    const FOUNDATION: &str = "a=x-ss-video[0].fecControlVersion:1\r\n";
    let foundation = format!("{FOUNDATION}{}", DESCRIBE.replace("a=x-rl-control:0x5530,0x5536\r\n", ""));
    let mut p = params(None);
    p.config.video_fec = rubylight_protocol::fec_report::FecChoice::Auto;

    // Foundation Sunshine: the ANNOUNCE asks for the choice and the summaries go out.
    let outcome = handshake_with(p.clone(), foundation.clone());
    assert!(outcome.fec_summaries);
    assert!(outcome.sdp.contains(
        "a=x-ml-video.fecPercentage:-1 \r\na=x-ml-video.fecSummaryVersion:1 \r\n"
    ));
    let mut fixed = p.clone();
    fixed.config.video_fec = rubylight_protocol::fec_report::FecChoice::Fixed(150);
    let outcome = handshake_with(fixed, foundation.clone());
    assert!(outcome.sdp.contains("a=x-ml-video.fecPercentage:100 \r\n"), "capped at 100");

    let plain = |outcome: RtspOutcome| {
        assert!(!outcome.fec_summaries);
        assert!(!outcome.sdp.contains("x-ml-video.fec"), "{}", outcome.sdp);
    };
    // Rubylight keeps its own (rlFecPercentage and 0x5539), even if it ever said both.
    plain(handshake_with(p.clone(), DESCRIBE.replace("0x5536", "0x5536,0x5539")));
    plain(handshake_with(
        p.clone(),
        format!("{FOUNDATION}{}", DESCRIBE.replace("0x5536", "0x5536,0x5539")),
    ));
    // Plain Sunshine and Apollo say nothing; another version is not this one.
    plain(handshake_with(p.clone(), DESCRIBE.replace("a=x-rl-control:0x5530,0x5536\r\n", "")));
    plain(handshake_with(
        p.clone(),
        foundation.replace("fecControlVersion:1", "fecControlVersion:2"),
    ));
    // GameStream hosts never get it.
    let mut gfe = p.clone();
    gfe.app_version = "7.1.431.0".into();
    plain(handshake_with(gfe, foundation.clone()));
    // PyroWave keeps its own FEC.
    let mut pyrowave = p;
    pyrowave.server_codec_mode_support |= SCM_PYROWAVE;
    pyrowave.config.supported_video_formats |= VIDEO_FORMAT_PYROWAVE;
    let outcome = handshake_with(
        pyrowave,
        format!("{foundation}a=rtpmap:99 PYROWAVE/90000\r\n{PYROWAVE_BITSTREAM}\r\n"),
    );
    assert_eq!(outcome.negotiated_video_format, VIDEO_FORMAT_PYROWAVE);
    plain(outcome);
}

#[test]
fn configuration_checks() {
    let mut p = params(None);
    p.config.packet_size = 15;
    assert!(Handshake::new(p).is_err());
    let mut p = params(None);
    p.server_codec_mode_support = 0;
    assert!(Handshake::new(p).is_err());
    // GameStream at 4K loses H.264 RFI; Sunshine keeps it.
    let mut p = params(None);
    p.app_version = "7.1.431.0".into();
    p.config.width = 3840;
    p.config.height = 2160;
    p.config.video_capabilities = CAPABILITY_REFERENCE_FRAME_INVALIDATION_AVC;
    let handshake = Handshake::new(p.clone()).unwrap();
    assert_eq!(handshake.out.video_capabilities, 0);
    p.app_version = "7.1.431.-1".into();
    assert_eq!(
        Handshake::new(p).unwrap().out.video_capabilities,
        CAPABILITY_REFERENCE_FRAME_INVALIDATION_AVC
    );
}

#[test]
fn surround_714_handshake_succeeds() {
    let mut p = params(None);
    p.config.audio = AudioConfiguration::SURROUND_714;
    let mut handshake = Handshake::new(p).unwrap();
    run(&mut handshake, sunshine_host);
    let outcome = handshake.finish().unwrap();
    assert_eq!(
        outcome.opus.normal.channel_count,
        rubylight_protocol::audio_ext::CHANNELS_714
    );
}

#[test]
fn transact_aborts_promptly_when_interrupted_during_retry_or_wait() {
    use std::net::TcpListener;
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};

    // Connection refused retries abort well before 500ms * 20 retries.
    let closed_port = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap()
    };
    let interrupted = AtomicBool::new(false);
    let flag = &interrupted;
    let start = Instant::now();
    std::thread::scope(|s| {
        s.spawn(|| {
            std::thread::sleep(Duration::from_millis(60));
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
        });
        let err = super::transport::transact(closed_port, b"OPTIONS * RTSP/1.0\r\n\r\n", flag, false, |_| {})
            .unwrap_err();
        assert!(matches!(err, RtspError::Interrupted), "{err:?}");
    });
    assert!(start.elapsed() < Duration::from_secs(1));
}

#[test]
fn transact_retries_a_connection_the_host_closes_without_an_answer() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::AtomicBool;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let host = std::thread::spawn(move || {
        // Still setting up: takes the request and hangs up.
        let (mut first, _) = listener.accept().unwrap();
        let _ = first.read(&mut [0u8; 64]);
        drop(first);
        let (mut second, _) = listener.accept().unwrap();
        let _ = second.read(&mut [0u8; 64]);
        second.write_all(b"RTSP/1.0 200 OK\r\nCSeq: 1\r\n\r\n").unwrap();
    });
    let warnings = std::sync::Mutex::new(Vec::new());
    let response = super::transport::transact(
        address,
        b"OPTIONS * RTSP/1.0\r\nCSeq: 1\r\n\r\n",
        &AtomicBool::new(false),
        false,
        |m| warnings.lock().unwrap().push(m.to_owned()),
    )
    .unwrap();
    host.join().unwrap();
    assert!(response.starts_with(b"RTSP/1.0 200 OK"));
    let warnings = warnings.into_inner().unwrap();
    assert!(warnings.iter().any(|w| w.contains("answered RTSP after 1 retries")), "{warnings:?}");
}
