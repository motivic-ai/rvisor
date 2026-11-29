#![forbid(unsafe_code)]

//! Real loopback TCP transport (`tokio::net::TcpListener` / `TcpStream` with `TCP_NODELAY`)
//! implementing OpenRaft v0.10's `RaftNetworkFactory` and `RaftNetworkV2`, including
//! native pipelined bidirectional `stream_append`!

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures_util::{Stream, StreamExt};
use openraft::BasicNode;
use openraft::base::{BoxFuture, BoxStream};
use openraft::error::{RPCError, ReplicationClosed, StreamingError, Unreachable};
use openraft::network::{RPCOption, RaftNetworkFactory, RaftNetworkV2};
use openraft::raft::{
    AppendEntriesRequest, AppendResult, SnapshotResponse, StreamAppendResult, VoteRequest,
    VoteResponse,
};
use openraft::storage::Snapshot;
use openraft::type_config::alias::{SnapshotMetaOf, SnapshotOf, VoteOf};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use crate::{OpenRaft, TypeConfig};

const MODE_UNARY: u8 = 1;
const MODE_STREAM_APPEND: u8 = 2;

#[derive(Serialize, Deserialize)]
enum UnaryReq {
    Append(AppendEntriesRequest<TypeConfig>),
    Vote(VoteRequest<TypeConfig>),
    PreVote(VoteRequest<TypeConfig>),
    FullSnapshot {
        vote: VoteOf<TypeConfig>,
        meta: SnapshotMetaOf<TypeConfig>,
        data: Vec<u8>,
    },
}

#[derive(Serialize, Deserialize)]
enum UnaryResp {
    Append(StreamAppendResult<TypeConfig>),
    Vote(VoteResponse<TypeConfig>),
    FullSnapshot(SnapshotResponse<TypeConfig>),
    Err(String),
}

async fn write_frame<W: AsyncWriteExt + Unpin>(w: &mut W, bytes: &[u8]) -> io::Result<()> {
    w.write_all(&(bytes.len() as u32).to_le_bytes()).await?;
    w.write_all(bytes).await?;
    Ok(())
}

async fn read_frame<R: AsyncReadExt + Unpin>(r: &mut R) -> io::Result<Vec<u8>> {
    let mut len_buf = [0u8; 4];
    r.read_exact(&mut len_buf).await?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 || len > 128 * 1024 * 1024 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid frame len {len}"),
        ));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf).await?;
    Ok(buf)
}

/// Running TCP RPC server for a single OpenRaft node, abortable immediately on node kill.
pub struct TcpRpcServer {
    pub local_addr: SocketAddr,
    stopped: Arc<AtomicBool>,
    accept_task: JoinHandle<()>,
    conn_tasks: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl TcpRpcServer {
    pub async fn bind_pre() -> io::Result<(TcpListener, SocketAddr)> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        Ok((listener, addr))
    }

    pub fn serve(listener: TcpListener, local_addr: SocketAddr, raft: OpenRaft) -> Self {
        let stopped = Arc::new(AtomicBool::new(false));
        let conn_tasks: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));

        let stopped_bg = Arc::clone(&stopped);
        let tasks_bg = Arc::clone(&conn_tasks);

        let accept_task = tokio::spawn(async move {
            loop {
                if stopped_bg.load(Ordering::Acquire) {
                    break;
                }
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                if stopped_bg.load(Ordering::Acquire) {
                    break;
                }
                let _ = stream.set_nodelay(true);
                let raft_c = raft.clone();
                let stopped_c = Arc::clone(&stopped_bg);
                let h = tokio::spawn(async move {
                    handle_connection(stream, raft_c, stopped_c).await;
                });
                tasks_bg.lock().await.push(h);
            }
        });

        Self {
            local_addr,
            stopped,
            accept_task,
            conn_tasks,
        }
    }

    /// Immediately kill the listener and abort all open connection handlers.
    pub async fn kill(&self) {
        self.stopped.store(true, Ordering::Release);
        self.accept_task.abort();
        let mut guard = self.conn_tasks.lock().await;
        for h in guard.drain(..) {
            h.abort();
        }
    }
}

async fn handle_connection(mut stream: TcpStream, raft: OpenRaft, stopped: Arc<AtomicBool>) {
    let mut mode = [0u8; 1];
    if stream.read_exact(&mut mode).await.is_err() {
        return;
    }

    match mode[0] {
        MODE_UNARY => {
            while !stopped.load(Ordering::Acquire) {
                let Ok(frame) = read_frame(&mut stream).await else {
                    break;
                };
                let Ok(req) = bincode::deserialize::<UnaryReq>(&frame) else {
                    break;
                };
                let resp = match req {
                    UnaryReq::Append(rpc) => match raft.append_entries(rpc).await {
                        Ok(r) => UnaryResp::Append(r.map_err(Into::into)),
                        Err(e) => UnaryResp::Err(e.to_string()),
                    },
                    UnaryReq::Vote(rpc) => match raft.vote(rpc).await {
                        Ok(r) => UnaryResp::Vote(r),
                        Err(e) => UnaryResp::Err(e.to_string()),
                    },
                    UnaryReq::PreVote(rpc) => match raft.pre_vote(rpc).await {
                        Ok(r) => UnaryResp::Vote(r),
                        Err(e) => UnaryResp::Err(e.to_string()),
                    },
                    UnaryReq::FullSnapshot { vote, meta, data } => {
                        let snap = Snapshot {
                            meta,
                            snapshot: data,
                        };
                        match raft.install_full_snapshot(vote, snap).await {
                            Ok(r) => UnaryResp::FullSnapshot(r),
                            Err(e) => UnaryResp::Err(e.to_string()),
                        }
                    }
                };
                let Ok(encoded) = bincode::serialize(&resp) else {
                    break;
                };
                if write_frame(&mut stream, &encoded).await.is_err() {
                    break;
                }
            }
        }
        MODE_STREAM_APPEND => {
            // Native OpenRaft 0.10 pipelined bidirectional stream_append over TCP!
            let (mut reader, mut writer) = stream.into_split();
            let (req_tx, req_rx) =
                tokio::sync::mpsc::channel::<AppendEntriesRequest<TypeConfig>>(64);
            let stopped_r = Arc::clone(&stopped);

            let reader_task = tokio::spawn(async move {
                while !stopped_r.load(Ordering::Acquire) {
                    let Ok(frame) = read_frame(&mut reader).await else {
                        break;
                    };
                    let Ok(rpc) = bincode::deserialize::<AppendEntriesRequest<TypeConfig>>(&frame)
                    else {
                        break;
                    };
                    if req_tx.send(rpc).await.is_err() {
                        break;
                    }
                }
            });

            struct AbortGuard(JoinHandle<()>);
            impl Drop for AbortGuard {
                fn drop(&mut self) {
                    self.0.abort();
                }
            }
            let _reader_guard = AbortGuard(reader_task);

            let input_stream = futures_util::stream::unfold(req_rx, |mut rx| async move {
                rx.recv().await.map(|item| (item, rx))
            });
            let mut resp_stream = Box::pin(raft.stream_append(input_stream));

            while let Some(item) = resp_stream.next().await {
                if stopped.load(Ordering::Acquire) {
                    break;
                }
                let wire_item: Result<StreamAppendResult<TypeConfig>, String> = match item {
                    Ok(res) => Ok(res.map_err(Into::into)),
                    Err(fatal) => Err(fatal.to_string()),
                };
                let Ok(encoded) = bincode::serialize(&wire_item) else {
                    break;
                };
                if write_frame(&mut writer, &encoded).await.is_err() {
                    break;
                }
            }
        }
        _ => {}
    }
}

/// Network factory producing per-target persistent TCP clients.
#[derive(Clone, Default)]
pub struct TcpNetworkFactory;

impl RaftNetworkFactory<TypeConfig> for TcpNetworkFactory {
    type Network = TcpNetworkClient;

    async fn new_client(&mut self, _target: u64, node: &BasicNode) -> Self::Network {
        TcpNetworkClient {
            addr: node.addr.clone(),
            unary_conn: None,
        }
    }
}

pub struct TcpNetworkClient {
    addr: String,
    unary_conn: Option<TcpStream>,
}

impl TcpNetworkClient {
    async fn call_unary(
        &mut self,
        req: UnaryReq,
        timeout: Duration,
    ) -> Result<UnaryResp, RPCError<TypeConfig>> {
        let encoded =
            bincode::serialize(&req).map_err(|e| RPCError::Unreachable(Unreachable::new(&e)))?;

        // Reconnect once if a cached persistent connection was closed.
        for attempt in 0..2 {
            if self.unary_conn.is_none() {
                let conn_fut = TcpStream::connect(&self.addr);
                let stream = tokio::time::timeout(timeout, conn_fut)
                    .await
                    .map_err(|_| {
                        RPCError::Unreachable(Unreachable::new(&io::Error::new(
                            io::ErrorKind::TimedOut,
                            "connect timeout",
                        )))
                    })?
                    .map_err(|e| RPCError::Unreachable(Unreachable::new(&e)))?;
                let _ = stream.set_nodelay(true);
                let mut s = stream;
                s.write_all(&[MODE_UNARY])
                    .await
                    .map_err(|e| RPCError::Unreachable(Unreachable::new(&e)))?;
                self.unary_conn = Some(s);
            }

            let s = self.unary_conn.as_mut().unwrap();
            let io_fut = async {
                write_frame(s, &encoded).await?;
                read_frame(s).await
            };
            match tokio::time::timeout(timeout, io_fut).await {
                Ok(Ok(reply_bytes)) => {
                    let resp: UnaryResp = bincode::deserialize(&reply_bytes)
                        .map_err(|e| RPCError::Unreachable(Unreachable::new(&e)))?;
                    return Ok(resp);
                }
                Ok(Err(e)) => {
                    self.unary_conn = None;
                    if attempt == 1 {
                        return Err(RPCError::Unreachable(Unreachable::new(&e)));
                    }
                }
                Err(_) => {
                    self.unary_conn = None;
                    return Err(RPCError::Unreachable(Unreachable::new(&io::Error::new(
                        io::ErrorKind::TimedOut,
                        "rpc timeout",
                    ))));
                }
            }
        }
        Err(RPCError::Unreachable(Unreachable::new(&io::Error::other(
            "unreachable",
        ))))
    }
}

impl RaftNetworkV2<TypeConfig> for TcpNetworkClient {
    type SnapshotData = Vec<u8>;

    async fn append_entries(
        &mut self,
        rpc: AppendEntriesRequest<TypeConfig>,
        option: RPCOption,
    ) -> Result<AppendResult<TypeConfig>, RPCError<TypeConfig>> {
        match self
            .call_unary(UnaryReq::Append(rpc), option.hard_ttl())
            .await?
        {
            UnaryResp::Append(res) => Ok(res.map_err(Into::into)),
            UnaryResp::Err(msg) => Err(RPCError::Unreachable(Unreachable::new(&io::Error::other(
                msg,
            )))),
            _ => Err(RPCError::Unreachable(Unreachable::new(&io::Error::other(
                "unexpected reply",
            )))),
        }
    }

    fn stream_append<'s, S>(
        &'s mut self,
        mut input: S,
        option: RPCOption,
    ) -> BoxFuture<
        's,
        Result<
            BoxStream<'s, Result<AppendResult<TypeConfig>, RPCError<TypeConfig>>>,
            RPCError<TypeConfig>,
        >,
    >
    where
        S: Stream<Item = AppendEntriesRequest<TypeConfig>> + Send + Unpin + 'static,
    {
        let addr = self.addr.clone();
        let timeout = option.soft_ttl().max(Duration::from_millis(500));
        Box::pin(async move {
            let mut stream = tokio::time::timeout(timeout, TcpStream::connect(&addr))
                .await
                .map_err(|_| {
                    RPCError::Unreachable(Unreachable::new(&io::Error::new(
                        io::ErrorKind::TimedOut,
                        "stream connect timeout",
                    )))
                })?
                .map_err(|e| RPCError::Unreachable(Unreachable::new(&e)))?;
            let _ = stream.set_nodelay(true);
            stream
                .write_all(&[MODE_STREAM_APPEND])
                .await
                .map_err(|e| RPCError::Unreachable(Unreachable::new(&e)))?;

            let (reader, mut writer) = stream.into_split();

            // Background task streams pipelined AppendEntries frames straight to TCP without waiting.
            let writer_task = tokio::spawn(async move {
                while let Some(req) = input.next().await {
                    let Ok(bytes) = bincode::serialize(&req) else {
                        break;
                    };
                    if write_frame(&mut writer, &bytes).await.is_err() {
                        break;
                    }
                }
            });

            // Response stream reads pipelined replies asynchronously.
            struct StreamState {
                reader: tokio::net::tcp::OwnedReadHalf,
                writer_task: JoinHandle<()>,
                done: bool,
            }

            impl Drop for StreamState {
                fn drop(&mut self) {
                    self.writer_task.abort();
                }
            }

            let out = futures_util::stream::unfold(
                StreamState {
                    reader,
                    writer_task,
                    done: false,
                },
                |mut st| async move {
                    if st.done {
                        return None;
                    }
                    match read_frame(&mut st.reader).await {
                        Ok(bytes) => {
                            let parsed: Result<Result<StreamAppendResult<TypeConfig>, String>, _> =
                                bincode::deserialize(&bytes);
                            match parsed {
                                Ok(Ok(res)) => Some((Ok(res.map_err(Into::into)), st)),
                                Ok(Err(msg)) => {
                                    st.done = true;
                                    Some((
                                        Err(RPCError::Unreachable(Unreachable::new(
                                            &io::Error::other(msg),
                                        ))),
                                        st,
                                    ))
                                }
                                Err(e) => {
                                    st.done = true;
                                    Some((Err(RPCError::Unreachable(Unreachable::new(&e))), st))
                                }
                            }
                        }
                        Err(e) => {
                            st.done = true;
                            Some((Err(RPCError::Unreachable(Unreachable::new(&e))), st))
                        }
                    }
                },
            );

            Ok(Box::pin(out)
                as BoxStream<
                    's,
                    Result<AppendResult<TypeConfig>, RPCError<TypeConfig>>,
                >)
        })
    }

    async fn vote(
        &mut self,
        rpc: VoteRequest<TypeConfig>,
        option: RPCOption,
    ) -> Result<VoteResponse<TypeConfig>, RPCError<TypeConfig>> {
        match self
            .call_unary(UnaryReq::Vote(rpc), option.hard_ttl())
            .await?
        {
            UnaryResp::Vote(r) => Ok(r),
            UnaryResp::Err(msg) => Err(RPCError::Unreachable(Unreachable::new(&io::Error::other(
                msg,
            )))),
            _ => Err(RPCError::Unreachable(Unreachable::new(&io::Error::other(
                "unexpected reply",
            )))),
        }
    }

    async fn pre_vote(
        &mut self,
        rpc: VoteRequest<TypeConfig>,
        option: RPCOption,
    ) -> Result<VoteResponse<TypeConfig>, RPCError<TypeConfig>> {
        match self
            .call_unary(UnaryReq::PreVote(rpc), option.hard_ttl())
            .await?
        {
            UnaryResp::Vote(r) => Ok(r),
            UnaryResp::Err(msg) => Err(RPCError::Unreachable(Unreachable::new(&io::Error::other(
                msg,
            )))),
            _ => Err(RPCError::Unreachable(Unreachable::new(&io::Error::other(
                "unexpected reply",
            )))),
        }
    }

    async fn full_snapshot(
        &mut self,
        vote: VoteOf<TypeConfig>,
        snapshot: SnapshotOf<TypeConfig, Vec<u8>>,
        _cancel: impl Future<Output = ReplicationClosed> + Send + 'static,
        option: RPCOption,
    ) -> Result<SnapshotResponse<TypeConfig>, StreamingError<TypeConfig>> {
        let req = UnaryReq::FullSnapshot {
            vote,
            meta: snapshot.meta,
            data: snapshot.snapshot,
        };
        match self
            .call_unary(req, option.hard_ttl().max(Duration::from_secs(5)))
            .await
        {
            Ok(UnaryResp::FullSnapshot(r)) => Ok(r),
            Ok(UnaryResp::Err(msg)) => Err(StreamingError::Unreachable(Unreachable::new(
                &io::Error::other(msg),
            ))),
            Ok(_) => Err(StreamingError::Unreachable(Unreachable::new(
                &io::Error::other("unexpected snapshot reply"),
            ))),
            Err(RPCError::Unreachable(u)) => Err(StreamingError::Unreachable(u)),
            Err(e) => Err(StreamingError::Unreachable(Unreachable::new(&e))),
        }
    }
}
