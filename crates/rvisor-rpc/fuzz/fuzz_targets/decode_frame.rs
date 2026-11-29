#![no_main]

//! libFuzzer target for the `rvisor-rpc` (`RVRP`) frame and schema decoders.
//!
//! Note: `libfuzzer_sys::fuzz_target!` expands in-crate to an FFI `#[export_name]`
//! symbol and raw slice conversion, so `#![forbid(unsafe_code)]` is not placed on
//! this standalone fuzz harness (while the entire `rvisor-rpc` library, binary,
//! tests, and benchmarks enforce `#![forbid(unsafe_code)]`).
//!
//! Run with cargo-fuzz (nightly):
//! ```sh
//! cd crates/rvisor-rpc && cargo +nightly fuzz run decode_frame
//! ```

use libfuzzer_sys::fuzz_target;
use rvisor_rpc::edge::{
    CreateSandboxRequest, CreateSandboxResponse, ExecStreamChunk, ExecStreamRequest,
    GetSandboxRequest, ListSandboxesRequest, ListSandboxesResponse, SandboxRecord,
    TerminateSandboxRequest, TerminateSandboxResponse,
};
use rvisor_rpc::{
    FRAME_END_STREAM, FRAME_HELLO, FRAME_OPEN, FrameHeader, HelloPayload, RawFrame,
    decode_end_stream_payload, decode_open_payload_with_flags,
};

fuzz_target!(|data: &[u8]| {
    if let Ok(hdr) = FrameHeader::decode_slice(data) {
        let _ = hdr.validate(64 * 1024);
    }

    let mut pos = 0usize;
    for _ in 0..16 {
        match RawFrame::try_decode(data, &mut pos, 64 * 1024) {
            Ok(Some(frame)) => {
                match frame.header.frame_type {
                    FRAME_HELLO => {
                        let _ = HelloPayload::decode(&frame.payload);
                    }
                    FRAME_OPEN => {
                        let _ =
                            decode_open_payload_with_flags(frame.header.flags, &frame.payload);
                    }
                    FRAME_END_STREAM => {
                        let _ = decode_end_stream_payload(frame.header.flags, &frame.payload);
                    }
                    _ => {}
                }
                let mut re = Vec::new();
                frame.encode_into(&mut re);
                let mut rpos = 0usize;
                let back = RawFrame::try_decode(&re, &mut rpos, 64 * 1024)
                    .expect("valid frame re-decode")
                    .expect("complete frame");
                assert_eq!(back, frame);
            }
            Ok(None) | Err(_) => break,
        }
    }

    let flags = data.first().copied().unwrap_or(0);
    let _ = HelloPayload::decode(data);
    let _ = decode_open_payload_with_flags(flags, data);
    let _ = decode_end_stream_payload(flags, data);

    let _ = CreateSandboxRequest::decode(data);
    let _ = CreateSandboxResponse::decode(data);
    let _ = GetSandboxRequest::decode(data);
    let _ = SandboxRecord::decode(data);
    let _ = ListSandboxesRequest::decode(data);
    let _ = ListSandboxesResponse::decode(data);
    let _ = TerminateSandboxRequest::decode(data);
    let _ = TerminateSandboxResponse::decode(data);
    let _ = ExecStreamRequest::decode(data);
    let _ = ExecStreamChunk::decode(data);
});
