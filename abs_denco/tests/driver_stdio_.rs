//! D0 S1：同步 `std::io` 驱动（`abs_denco::driver::sync`）的集成测试。
//!
//! 使用 `driver_support` 里的最小「长度前缀」codec 覆盖驱动契约：内存设备往返、
//! 1 字节窗口（由调用方提供的 1 字节缓冲）、EOF 合成、状态机错误偏移、设备写错误、
//! 空窗口返回 `Contract`、阻塞 UDS 往返。

mod driver_support;

use std::io::Cursor;

use abs_denco::{
    de::TrDecodeError,
    driver::{DriverError, sync},
};

use driver_support::{FailingWriter, MiniDecoder, MiniEncoder, bad_length_header_, expected_wire_};

/// 驱动默认推荐窗口大小（仅测试用，驱动不再提供默认值）。
const WINDOW_: usize = 8192usize;

/// 验证内存设备（`Vec<u8>` 写端 + `Cursor` 读端）的编码/解码往返。
/// Verify encode/decode round trip over in-memory devices (`Vec<u8>` + `Cursor`).
///
/// - 测试目标 / Goal：同步驱动的 `encode` 写出合法 wire，`decode` 能还原原 payload；
///   窗口缓冲完全由调用方提供（驱动无堆分配）。
///   / `encode` emits a valid wire, `decode` restores the payload, and the window
///   buffer is supplied entirely by the caller (no driver-side allocation).
/// - 测试手段 / Method：用最小长度前缀 codec 编码一段 payload，再对同一条 wire 解码，
///   两次都传入调用方的栈数组窗口。
///   / Encode a payload with the mini length-prefixed codec, then decode the same wire,
///   passing caller-owned stack windows in both directions.
/// - 判定标准 / Criteria：编码字节等于预期 wire、返回值等于总字节数、解码值等于原 payload。
///   / Bytes equal the expected wire, the return value equals the total length, and the
///   decoded value equals the original payload.
#[test]
fn memory_roundtrip_() {
    let payload = b"hello denco driver".as_slice();
    let mut window = [0u8; WINDOW_];
    let mut wire = Vec::new();
    let mut encoder = MiniEncoder::new_(payload);
    let n = sync::encode::<[u8], _, _>(&mut encoder, &mut wire, &mut window)
        .expect("内存设备编码不应失败");
    assert_eq!(n, payload.len() + 4usize);
    assert_eq!(wire, expected_wire_(payload));

    let mut reader = Cursor::new(wire);
    let out =
        sync::decode(MiniDecoder::new_(), &mut reader, &mut window).expect("内存设备解码不应失败");
    assert_eq!(out, payload);
}

/// 验证空 payload（只有长度头）的往返。
/// Verify the round trip of an empty payload (length header only).
///
/// - 测试目标 / Goal：零长度消息也是合法消息，不能被当成 EOF。
///   / A zero-length message is valid and must not be treated as EOF.
/// - 测试手段 / Method：编码空 payload 得到 4 字节 wire，再解码（调用方窗口）。
///   / Encode an empty payload (a 4-byte wire) and decode it back with a caller window.
/// - 判定标准 / Criteria：wire 等于 `[0, 0, 0, 0]`，解码结果是空 `Vec`。
///   / The wire equals `[0, 0, 0, 0]` and the decoded value is an empty `Vec`.
#[test]
fn empty_payload_roundtrip_() {
    let mut window = [0u8; WINDOW_];
    let mut wire = Vec::new();
    let mut encoder = MiniEncoder::new_(&[]);
    sync::encode::<[u8], _, _>(&mut encoder, &mut wire, &mut window).expect("空 payload 编码");
    assert_eq!(wire, vec![0u8, 0u8, 0u8, 0u8]);

    let mut reader = Cursor::new(wire);
    let out = sync::decode(MiniDecoder::new_(), &mut reader, &mut window).expect("空 payload 解码");
    assert!(out.is_empty());
}

/// 验证 1 字节窗口与默认大小窗口的输出完全一致，且 1 字节窗口可解码。
/// Verify the 1-byte window produces byte-identical output and can decode.
///
/// - 测试目标 / Goal：窗口大小只影响单次搬运量，不改变 wire 与解码结果。
///   / Window size only affects transfer granularity, not the wire or decoded value.
/// - 测试手段 / Method：同一 payload 分别用 64 字节窗口与 1 字节窗口编码，再分别解码。
///   / Encode the same payload with a 64-byte window and a 1-byte window, then decode both.
/// - 判定标准 / Criteria：两种窗口的 wire 逐字节相等，1 字节窗口解码值等于原 payload。
///   / Both wires are byte-identical and the 1-byte-window decode equals the payload.
#[test]
fn one_byte_window_matches_default_() {
    let payload = b"denco-1byte-window".as_slice();

    let mut window = [0u8; WINDOW_];
    let mut wire_default = Vec::new();
    let mut encoder = MiniEncoder::new_(payload);
    sync::encode::<[u8], _, _>(&mut encoder, &mut wire_default, &mut window).expect("大窗口编码");

    let mut window_one = [0u8; 1usize];
    let mut wire_one = Vec::new();
    let mut encoder = MiniEncoder::new_(payload);
    sync::encode::<[u8], _, _>(&mut encoder, &mut wire_one, &mut window_one)
        .expect("1 字节窗口编码");
    assert_eq!(wire_one, wire_default);
    assert_eq!(wire_one, expected_wire_(payload));

    let mut reader = Cursor::new(wire_one);
    let out =
        sync::decode(MiniDecoder::new_(), &mut reader, &mut window_one).expect("1 字节窗口解码");
    assert_eq!(out, payload);
}

/// 验证空窗口在需要读取/写出时返回 `Contract`，而不是静默挂起或 panic。
/// Verify an empty window reports `Contract` when progress is required.
///
/// - 测试目标 / Goal：调用方传空窗口时驱动有明确错误，不会死循环/panic。
///   / The driver reports a clear error (no hang, no panic) when the caller passes an
///   empty window and progress requires one.
/// - 测试手段 / Method：分别用空窗口解码非空输入、编码非空消息。
///   / Decode non-empty input and encode a non-empty message with empty windows.
/// - 判定标准 / Criteria：两次都返回 `DriverError::Contract`。
///   / Both calls return `DriverError::Contract`.
#[test]
fn empty_window_reports_contract_() {
    let mut empty_window: [u8; 0] = [];
    let mut input: &[u8] = &[5u8, 0u8, 0u8, 0u8, 1u8, 2u8, 3u8, 4u8, 5u8];
    match sync::decode(MiniDecoder::new_(), &mut input, &mut empty_window) {
        Err(DriverError::Contract) => {}
        other => panic!("空窗口解码应报 Contract，实际：{other:?}"),
    }

    let mut wire = Vec::new();
    let mut encoder = MiniEncoder::new_(b"non-empty".as_slice());
    match sync::encode::<[u8], _, _>(&mut encoder, &mut wire, &mut empty_window) {
        Err(DriverError::Contract) => {}
        other => panic!("空窗口编码应报 Contract，实际：{other:?}"),
    }
}

/// 验证空输入与截断输入都报告 `UnexpectedEof`，且 `sum` 是已消费字节数。
/// Verify empty and truncated inputs report `UnexpectedEof` with consumed bytes.
///
/// - 测试目标 / Goal：EOF 由驱动合成（状态机没有 end-of-input 信号），并携带偏移。
///   / EOF is synthesized by the driver (machines have no end-of-input signal) and
///   carries the consumed-byte offset.
/// - 测试手段 / Method：分别用空切片与只含 2 字节长度头的切片调用解码。
///   / Decode from an empty slice and from a slice with a 2-byte partial header.
/// - 判定标准 / Criteria：两次都返回 `DriverError::UnexpectedEof`，`sum` 分别为 0 与 2，
///   且 `is_unexpected_eof()` 为真。
///   / Both return `UnexpectedEof` with `sum` 0 and 2 respectively and
///   `is_unexpected_eof()` is true.
#[test]
fn decode_eof_reports_unexpected_eof_() {
    let mut window = [0u8; WINDOW_];
    let mut empty: &[u8] = &[];
    match sync::decode(MiniDecoder::new_(), &mut empty, &mut window) {
        Err(err) => {
            assert!(err.is_unexpected_eof(), "空输入应报 EOF，实际：{err:?}");
            assert_eq!(err.to_string(), "输入提前结束（EOF 前已消费 0 字节）");
        }
        Ok(_) => panic!("空输入不应解码成功"),
    }

    let mut partial: &[u8] = &[5u8, 0u8];
    match sync::decode(MiniDecoder::new_(), &mut partial, &mut window) {
        Err(DriverError::UnexpectedEof { sum }) => assert_eq!(sum, 2usize),
        other => panic!("截断输入应报 EOF（sum=2），实际：{other:?}"),
    }
}

/// 验证状态机错误经 `DriverError::Machine` 原样携带偏移。
/// Verify machine errors keep their offsets through `DriverError::Machine`.
///
/// - 测试目标 / Goal：格式错误不丢失 `read()` / `sum()` 定位信息。
///   / Format errors keep their `read()` / `sum()` locations.
/// - 测试手段 / Method：构造「长度超过上限」的 4 字节坏头部交给解码器。
///   / Feed a 4-byte header whose length exceeds the codec limit.
/// - 判定标准 / Criteria：返回 `Machine` 变体，错误的 `read()` 与 `sum()` 都等于 4。
///   / The `Machine` variant is returned with `read()` and `sum()` both equal to 4.
#[test]
fn machine_error_carries_offset_() {
    let mut window = [0u8; WINDOW_];
    let bad = bad_length_header_();
    let mut input: &[u8] = &bad;
    match sync::decode(MiniDecoder::new_(), &mut input, &mut window) {
        Err(DriverError::Machine(err)) => {
            assert_eq!(TrDecodeError::read(&err), 4usize);
            assert_eq!(TrDecodeError::sum(&err), 4usize);
        }
        other => panic!("坏长度头应报状态机错误，实际：{other:?}"),
    }
}

/// 验证设备写错误经 `DriverError::Io` 返回。
/// Verify device write errors surface as `DriverError::Io`.
///
/// - 测试目标 / Goal：写端失败不被吞掉，也不被误报成状态机错误。
///   / Writer failures are neither swallowed nor misreported as machine errors.
/// - 测试手段 / Method：用「最多成功写 2 字节」的 `FailingWriter` 编码一条消息。
///   / Encode a message into a `FailingWriter` that only accepts 2 bytes.
/// - 判定标准 / Criteria：返回 `DriverError::Io`，且底层是 `BrokenPipe` 类别错误。
///   / The result is `DriverError::Io` wrapping a `BrokenPipe` error.
#[test]
fn write_error_reports_io_() {
    let payload = b"payload longer than the writer limit".as_slice();
    let mut window = [0u8; WINDOW_];
    let mut writer = FailingWriter::new_(2usize);
    let mut encoder = MiniEncoder::new_(payload);
    match sync::encode::<[u8], _, _>(&mut encoder, &mut writer, &mut window) {
        Err(DriverError::Io(err)) => assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe),
        other => panic!("写失败应报 Io(BrokenPipe)，实际：{other:?}"),
    }
}

/// 验证阻塞 UDS 上的双向往返（服务端阻塞解码/编码，客户端编码/解码）。
/// Verify a bidirectional round trip over a blocking Unix domain socket.
///
/// - 测试目标 / Goal：`std::io::Read/Write` 驱动可驱动真实 UDS 设备，服务端与客户端
///   各自解码一条消息、编码一条消息，窗口由各自调用方提供。
///   / The `std::io::Read/Write` driver works on real UDS devices: each side decodes
///   one message and encodes one message with its own caller-provided window.
/// - 测试手段 / Method：`UnixListener` 绑定临时短路径，服务端线程接受连接后用 1 字节
///   窗口解码请求、编码响应并 `shutdown(Write)`；客户端编码请求、解码响应。
///   / Bind a short temp socket path, accept in a server thread, decode the request with
///   the 1-byte window, encode the response and `shutdown(Write)`; the client encodes
///   the request and decodes the response.
/// - 判定标准 / Criteria：服务端收到的 payload 与客户端发出的一致，客户端收到的响应与
///   服务端发出的一致，且没有超时/挂起（读写超时 5 秒）。
///   / The server receives exactly the client payload and the client receives exactly the
///   server response, without hanging (5s read/write timeouts).
#[cfg(unix)]
#[test]
fn uds_roundtrip_() {
    use std::{net::Shutdown, os::unix::net::UnixListener, thread};

    use driver_support::SockGuard;

    let guard = SockGuard::new_("sync");
    let listener = UnixListener::bind(guard.path_()).expect("绑定临时 UDS");
    let request = b"uds-request".as_slice();
    let response = b"uds-response".as_slice();

    let server = thread::spawn(move || -> Result<(), String> {
        let (mut stream, _) = listener.accept().map_err(|e| e.to_string())?;
        driver_support::set_timeouts_(&stream).map_err(|e| e.to_string())?;
        let mut window = [0u8; 1usize];
        let got = sync::decode(MiniDecoder::new_(), &mut stream, &mut window)
            .map_err(|e| format!("服务端解码失败：{e:?}"))?;
        assert_eq!(got, request, "服务端解码值不符");
        let mut encoder = MiniEncoder::new_(response);
        sync::encode::<[u8], _, _>(&mut encoder, &mut stream, &mut window)
            .map_err(|e| format!("服务端编码失败：{e:?}"))?;
        stream
            .shutdown(Shutdown::Write)
            .map_err(|e| e.to_string())?;
        Ok(())
    });

    let mut client = std::os::unix::net::UnixStream::connect(guard.path_()).expect("连接临时 UDS");
    driver_support::set_timeouts_(&client).expect("客户端设置超时");
    let mut window = [0u8; 1usize];
    let mut encoder = MiniEncoder::new_(request);
    sync::encode::<[u8], _, _>(&mut encoder, &mut client, &mut window).expect("客户端编码请求");
    let got = sync::decode(MiniDecoder::new_(), &mut client, &mut window).expect("客户端解码响应");
    assert_eq!(got, response, "客户端解码值不符");

    server
        .join()
        .expect("服务端线程不应 panic")
        .expect("服务端流程");
}
