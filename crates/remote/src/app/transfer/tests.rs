use super::*;
use std::sync::atomic::{AtomicU64, Ordering};

/// 带自清理的临时根目录（不引入 `tempfile` 依赖）；名字带进程 id + 原子序号，并发测试互不踩。
struct TempRoot(PathBuf);

impl TempRoot {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let mut path = std::env::temp_dir();
        path.push(format!("rt-remote-xfer-{}-{tag}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn service(&self) -> Arc<FileService> {
        Arc::new(FileService::new(self.0.clone()))
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn hub(
    service: Option<Arc<FileService>>,
    local_root: PathBuf,
) -> (TransferHub, mpsc::UnboundedReceiver<TransferEvent>) {
    let (tx, rx) = mpsc::unbounded_channel();
    (TransferHub::new(service, local_root, tx), rx)
}

/// 排空事件通道。
fn drain(rx: &mut mpsc::UnboundedReceiver<TransferEvent>) -> Vec<TransferEvent> {
    let mut out = Vec::new();
    while let Ok(event) = rx.try_recv() {
        out.push(event);
    }
    out
}

/// 从回发消息里挑出 `accepted:true` 的 `FileAccept`，返回它声明的字节数。
fn expect_accept(replies: &[SessionMessage]) -> u64 {
    replies
        .iter()
        .find_map(|m| match m {
            SessionMessage::FileAccept {
                accepted: true,
                size,
                ..
            } => Some(*size),
            _ => None,
        })
        .expect("回发消息里应有 accepted:true 的 FileAccept")
}

/// 回发消息里是否有指向 `id` 的 `FileError`。
fn has_file_error(msgs: &[SessionMessage], id: u64) -> bool {
    msgs.iter()
        .any(|m| matches!(m, SessionMessage::FileError { id: mid, .. } if *mid == id))
}

/// 造一段可复现的伪随机字节（仅用于内容比对）。
fn pseudo_bytes(len: usize) -> Vec<u8> {
    let mut x: u32 = 0x1234_5678;
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        out.push(u8::try_from(x >> 24).unwrap_or(0));
    }
    out
}

/// 起一次下载请求，取出它分配的 id。
async fn start_download(hub: &mut TransferHub, path: &str) -> u64 {
    let req = hub
        .on_command(TransferCommand::Download {
            path: path.to_owned(),
        })
        .await
        .unwrap()
        .expect("下载应发出请求");
    match req {
        SessionMessage::FileDownloadRequest { id, .. } => id,
        other => panic!("应为 FileDownloadRequest，实得 {other:?}"),
    }
}

/// 用户取消必须连待决请求一起撤销：晚到的 `FileAccept{accepted:true}` 不得把已取消的传输拉起来。
#[tokio::test]
async fn cancel_during_pending_voids_late_accept() {
    let local = TempRoot::new("cancel-pending");
    let (mut ctrl, _rx) = hub(None, local.0.clone());
    let id = start_download(&mut ctrl, "/a.txt").await;
    assert!(ctrl.pending_download.is_some(), "发起后应有待决槽位");

    let cancel = ctrl
        .on_command(TransferCommand::Cancel { id })
        .await
        .unwrap()
        .expect("取消应回一条 FileError");
    assert!(matches!(cancel, SessionMessage::FileError { id: cid, .. } if cid == id));
    assert!(ctrl.pending_download.is_none(), "取消应清掉待决槽位");

    // 晚到的受理：id 还在，但待决槽位已撤销 → 不得开传输、不得落盘。
    let out = ctrl
        .on_message(SessionMessage::FileAccept {
            id,
            accepted: true,
            reason: None,
            size: 10,
        })
        .await
        .unwrap();
    assert!(has_file_error(&out, id), "对晚到的受理应回 FileError");
    assert!(ctrl.incoming.is_none(), "不得进入收块状态");
    assert!(ctrl.is_idle(), "取消后应完全空闲");
    assert!(!local.0.join("a.txt").exists(), "取消后不得创建目标文件");
}

/// 未被请求的受理（含重复受理）不得落盘，且要回 `FileError`。
#[tokio::test]
async fn unrequested_and_duplicate_accept_are_rejected() {
    let local = TempRoot::new("unrequested-accept");
    let (mut ctrl, _rx) = hub(None, local.0.clone());

    // 无任何待决请求时的受理。
    let out = ctrl
        .on_message(SessionMessage::FileAccept {
            id: 999,
            accepted: true,
            reason: None,
            size: 5,
        })
        .await
        .unwrap();
    assert!(has_file_error(&out, 999), "未经请求的受理应回 FileError");
    assert!(ctrl.incoming.is_none(), "不得进入收块状态");

    // 正常发起并受理一次。
    let id = start_download(&mut ctrl, "/x.bin").await;
    let out = ctrl
        .on_message(SessionMessage::FileAccept {
            id,
            accepted: true,
            reason: None,
            size: 5,
        })
        .await
        .unwrap();
    assert!(out.is_empty(), "正常受理无需回包");
    assert!(ctrl.incoming.is_some(), "受理后应进入收块状态");
    assert!(local.0.join("x.bin").exists(), "受理后应落地文件");

    // 同一 id 再来一次（重复受理）：回 FileError，且不产生第二个文件。
    let out = ctrl
        .on_message(SessionMessage::FileAccept {
            id,
            accepted: true,
            reason: None,
            size: 5,
        })
        .await
        .unwrap();
    assert!(has_file_error(&out, id), "重复受理应回 FileError");
    let files: Vec<_> = std::fs::read_dir(&local.0).unwrap().collect();
    assert_eq!(files.len(), 1, "重复受理不得创建第二个文件");
}

/// `accepted:false` 只清 id 匹配的那一个待决槽位。
#[tokio::test]
async fn rejection_only_clears_matching_pending() {
    let local = TempRoot::new("reject-match");
    let (mut ctrl, mut rx) = hub(None, local.0.clone());
    ctrl.pending_upload = Some(PendingUpload {
        id: 7,
        local: local.0.join("src"),
        remote: "/r".to_owned(),
    });
    ctrl.pending_download = Some(PendingDownload {
        id: 8,
        name: "n".to_owned(),
    });

    let _ = ctrl
        .on_message(SessionMessage::FileAccept {
            id: 7,
            accepted: false,
            reason: Some("拒绝".to_owned()),
            size: 0,
        })
        .await
        .unwrap();

    assert!(ctrl.pending_upload.is_none(), "id 匹配的待决槽位应被清掉");
    assert!(
        ctrl.pending_download.is_some(),
        "另一个待决槽位必须原样保留"
    );
    assert!(drain(&mut rx)
        .iter()
        .any(|e| matches!(e, TransferEvent::Failed { id: 7, .. })));
}

/// 无对应 `incoming` 的数据块被拒。
#[tokio::test]
async fn chunk_without_incoming_is_rejected() {
    let local = TempRoot::new("chunk-orphan");
    let (mut ctrl, _rx) = hub(None, local.0.clone());
    let out = ctrl
        .on_message(SessionMessage::FileChunk {
            id: 1,
            data: vec![0; 4],
        })
        .await
        .unwrap();
    assert!(has_file_error(&out, 1));
}

/// id 不匹配的数据块被拒，且不影响在途的 `incoming`。
#[tokio::test]
async fn chunk_id_mismatch_is_rejected() {
    let local = TempRoot::new("chunk-mismatch");
    let (mut ctrl, _rx) = hub(None, local.0.clone());
    let path = local.0.join("in.bin");
    let file = tokio::fs::File::create(&path).await.unwrap();
    ctrl.incoming = Some(Incoming {
        id: 5,
        file,
        done: 0,
        total: 100,
        local_path: path,
    });

    let out = ctrl
        .on_message(SessionMessage::FileChunk {
            id: 6,
            data: vec![0; 4],
        })
        .await
        .unwrap();
    assert!(has_file_error(&out, 6));
    assert!(ctrl.incoming.is_some(), "不匹配的块不得殃及在途传输");
}

/// 长度溢出与超过 `MAX_TRANSFER_BYTES` 都回 `FileError` 并中断该次传输。
#[tokio::test]
async fn chunk_overflow_and_over_cap_abort() {
    let local = TempRoot::new("chunk-limit");
    let (mut ctrl, _rx) = hub(None, local.0.clone());

    let overflow = local.0.join("overflow.bin");
    let file = tokio::fs::File::create(&overflow).await.unwrap();
    ctrl.incoming = Some(Incoming {
        id: 1,
        file,
        done: u64::MAX - 1,
        total: 0,
        local_path: overflow,
    });
    let out = ctrl
        .on_message(SessionMessage::FileChunk {
            id: 1,
            data: vec![0; 4],
        })
        .await
        .unwrap();
    assert!(has_file_error(&out, 1), "溢出应回 FileError");
    assert!(ctrl.incoming.is_none(), "溢出应中断该次传输");

    let capped = local.0.join("capped.bin");
    let file = tokio::fs::File::create(&capped).await.unwrap();
    ctrl.incoming = Some(Incoming {
        id: 2,
        file,
        done: MAX_TRANSFER_BYTES,
        total: 0,
        local_path: capped,
    });
    let out = ctrl
        .on_message(SessionMessage::FileChunk {
            id: 2,
            data: vec![0; 1],
        })
        .await
        .unwrap();
    assert!(has_file_error(&out, 2), "超上限应回 FileError");
    assert!(ctrl.incoming.is_none(), "超上限应中断该次传输");
}

/// 收满的字节数与受理时声明的总数不符 = 有块在途中丢失：必须回 `FileError`，**不得**报
/// `Finished`（否则用户拿到一个被静默截断却显示「已完成」的文件）。这是纵深防御的机械锁：
/// 无论截断来自丢弃、源文件改动还是实现跑飞，都要变成显式错误。
#[tokio::test]
async fn short_incoming_transfer_reports_error_not_finished() {
    let local = TempRoot::new("short-incoming");
    let (mut ctrl, mut rx) = hub(None, local.0.clone());
    let dest = local.0.join("short.bin");
    let file = tokio::fs::File::create(&dest).await.unwrap();
    ctrl.incoming = Some(Incoming {
        id: 7,
        file,
        // 声明应收 100，实际只收到 40（中间丢了一块）。
        done: 40,
        total: 100,
        local_path: dest.clone(),
    });

    let out = ctrl
        .on_message(SessionMessage::FileDone { id: 7 })
        .await
        .unwrap();
    assert!(has_file_error(&out, 7), "字节数不符应回 FileError");
    assert!(ctrl.incoming.is_none(), "损坏的传输应被清掉");

    let events = drain(&mut rx);
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, TransferEvent::Finished { .. })),
        "不得报 Finished：那会让 UI 把截断文件当成完成"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, TransferEvent::Failed { id: 7, .. })),
        "应报 Failed 让 UI 看到损坏"
    );
}

/// `abort_all` 对 outgoing / incoming 各回一条 `FileError` 并清空状态，本地 `Failed` 照发。
#[tokio::test]
async fn abort_all_reports_and_clears() {
    let local = TempRoot::new("abort-all");
    let (mut ctrl, mut rx) = hub(None, local.0.clone());
    let src = tokio::fs::File::create(local.0.join("out.bin"))
        .await
        .unwrap();
    ctrl.outgoing = Some(Outgoing {
        id: 11,
        name: "out.bin".to_owned(),
        file: src,
        done: 0,
        total: 0,
    });
    let dst = tokio::fs::File::create(local.0.join("in.bin"))
        .await
        .unwrap();
    ctrl.incoming = Some(Incoming {
        id: 12,
        file: dst,
        done: 0,
        total: 0,
        local_path: local.0.join("in.bin"),
    });

    let msgs = ctrl.abort_all("坏了");
    assert_eq!(msgs.len(), 2, "每个被中断的传输一条 FileError");
    assert!(has_file_error(&msgs, 11));
    assert!(has_file_error(&msgs, 12));
    assert!(
        ctrl.outgoing.is_none() && ctrl.incoming.is_none(),
        "状态应清空"
    );

    let events = drain(&mut rx);
    assert!(events
        .iter()
        .any(|e| matches!(e, TransferEvent::Failed { id: 11, .. })));
    assert!(events
        .iter()
        .any(|e| matches!(e, TransferEvent::Failed { id: 12, .. })));
}

/// 已有在途/待决传输时，新的上传/下载被拒（报事件、不发请求）。
#[tokio::test]
async fn busy_rejects_second_transfer() {
    let local = TempRoot::new("busy");
    let (mut ctrl, mut rx) = hub(None, local.0.clone());
    let _ = start_download(&mut ctrl, "/first.bin").await;

    let second = ctrl
        .on_command(TransferCommand::Download {
            path: "/second.bin".to_owned(),
        })
        .await
        .unwrap();
    assert!(second.is_none(), "第二个下载不得发出请求");
    let src = local.0.join("local.bin");
    std::fs::write(&src, b"x").unwrap();
    let up = ctrl
        .on_command(TransferCommand::Upload {
            local: src.clone(),
            remote: "/u.bin".to_owned(),
        })
        .await
        .unwrap();
    assert!(up.is_none(), "待决期间的上传不得发出请求");
    assert!(drain(&mut rx)
        .iter()
        .any(|e| matches!(e, TransferEvent::Failed { id: 0, .. })));
}

/// 上传源超过上限被拒（发起阶段就挡下）。
#[tokio::test]
async fn upload_over_cap_is_rejected() {
    let local = TempRoot::new("upload-cap");
    let (mut ctrl, _rx) = hub(None, local.0.clone());
    let big = local.0.join("big.bin");
    crate::file::create_sparse_file(&big, MAX_TRANSFER_BYTES + 1).unwrap();

    let err = ctrl
        .on_command(TransferCommand::Upload {
            local: big,
            remote: "/big.bin".to_owned(),
        })
        .await;
    assert!(matches!(err, Err(RemoteError::Platform(_))), "超上限应报错");
}

/// `unique_path`：同名时依次 `name (1)`、`name (2)`，无扩展名也成立。
#[tokio::test]
async fn unique_path_avoids_conflicts() {
    let local = TempRoot::new("unique-path");
    std::fs::write(local.0.join("a.txt"), b"x").unwrap();
    assert_eq!(
        unique_path(&local.0, "a.txt").await,
        local.0.join("a (1).txt")
    );
    std::fs::write(local.0.join("a (1).txt"), b"x").unwrap();
    assert_eq!(
        unique_path(&local.0, "a.txt").await,
        local.0.join("a (2).txt")
    );
    assert_eq!(unique_path(&local.0, "b.txt").await, local.0.join("b.txt"));
    std::fs::write(local.0.join("noext"), b"x").unwrap();
    assert_eq!(
        unique_path(&local.0, "noext").await,
        local.0.join("noext (1)")
    );
}

/// 下载 happy path：请求 → 受理 → 推块 → 完成，两端状态机经消息来回即可跑通。
#[tokio::test]
async fn download_happy_path() {
    let share = TempRoot::new("dl-share");
    let dest = TempRoot::new("dl-dest");
    let payload = pseudo_bytes(150 * 1024);
    std::fs::write(share.0.join("source.bin"), &payload).unwrap();

    let (mut ctld, _ctld_rx) = hub(Some(share.service()), share.0.clone());
    let (mut ctrl, _ctrl_rx) = hub(None, dest.0.clone());

    let id = start_download(&mut ctrl, "/source.bin").await;
    let req = SessionMessage::FileDownloadRequest {
        id,
        path: "/source.bin".to_owned(),
    };

    let replies = ctld.on_message(req).await.unwrap();
    let size = expect_accept(&replies);
    assert_eq!(size, payload.len() as u64, "被控端应回报真实大小");
    ctrl.on_message(accept(id, size)).await.unwrap();
    assert!(ctrl.incoming.is_some(), "受理后控制器应进入收块状态");

    loop {
        let msg = ctld.next_outbound().await.unwrap().expect("应有出站消息");
        let done = matches!(msg, SessionMessage::FileDone { .. });
        ctrl.on_message(msg).await.unwrap();
        if done {
            break;
        }
    }

    assert_eq!(std::fs::read(dest.0.join("source.bin")).unwrap(), payload);
    assert!(ctrl.incoming.is_none(), "完成后应清空入站状态");
}

/// 上传 happy path：请求 → 受理 → 推块 → 完成，内容与源一致。
#[tokio::test]
async fn upload_happy_path() {
    let dest = TempRoot::new("ul-dest");
    let share = TempRoot::new("ul-share");
    let payload = pseudo_bytes(150 * 1024);
    let local = dest.0.join("upload-src.bin");
    std::fs::write(&local, &payload).unwrap();

    let (mut ctld, _ctld_rx) = hub(Some(share.service()), share.0.clone());
    let (mut ctrl, _ctrl_rx) = hub(None, dest.0.clone());

    let req = ctrl
        .on_command(TransferCommand::Upload {
            local,
            remote: "/up.bin".to_owned(),
        })
        .await
        .unwrap()
        .expect("上传应发出请求");
    let id = match req {
        SessionMessage::FileUploadRequest { id, .. } => id,
        other => panic!("应为 FileUploadRequest，实得 {other:?}"),
    };

    let replies = ctld.on_message(req).await.unwrap();
    let size = expect_accept(&replies);
    assert_eq!(size, payload.len() as u64);
    ctrl.on_message(accept(id, size)).await.unwrap();
    assert!(ctrl.outgoing.is_some(), "受理后控制器应开始推块");

    loop {
        let msg = ctrl.next_outbound().await.unwrap().expect("应有出站消息");
        let done = matches!(msg, SessionMessage::FileDone { .. });
        ctld.on_message(msg).await.unwrap();
        if done {
            break;
        }
    }

    assert_eq!(std::fs::read(share.0.join("up.bin")).unwrap(), payload);
    assert!(ctrl.outgoing.is_none(), "完成后应清空出站状态");
}
