package com.rusttunnel.controller.model

import org.json.JSONArray
import org.json.JSONObject

/**
 * 一个可被远程控制的在线客户端（`onState` 的 `peers` 元素）。
 *
 * 字段名以 Rust 侧 `RemotePeerInfo` 的序列化为准；解析时同时接受 snake_case 与
 * camelCase，未知字段一律忽略（契约 §5：Kotlin 必须容忍新增字段）。
 */
data class PeerInfo(
    val clientName: String,
    val displayName: String,
    val platform: String,
    val displays: Int,
) {
    /** 界面首选展示名；空则回落到客户端名。 */
    val label: String
        get() = displayName.ifBlank { clientName }
}

/** 被控端共享目录里的一个条目（状态 JSON 的 `remote_entries[]`；`path` 为无前导 `/` 的虚拟路径）。 */
data class RemoteFileEntry(
    val name: String,
    val path: String,
    val isDir: Boolean,
    val size: Long,
)

/** 在途 / 刚结束的一次文件传输（状态 JSON 的 `transfers[]`）。 */
data class RemoteTransfer(
    val id: Long,
    val name: String,
    /** `"download"` 或 `"upload"`。 */
    val direction: String,
    val done: Long,
    /** 总字节数；`0` 表示未知。 */
    val total: Long,
) {
    val isUpload: Boolean
        get() = direction == "upload"
}

/**
 * 一个活动远程会话摘要（状态 JSON 的 `sessions[]`；多开切换条 / 切换面板用）。
 *
 * 字段名以 Rust 侧 `SessionSummary` 的序列化为准（snake_case），解析时同样容忍 camelCase；
 * 会话级读数（`fps`/`kbps`/`mode` 顶层字段等）仍只属于焦点会话。
 */
data class RemoteSession(
    val sessionId: String,
    /** 对端展示名（被控端名）。 */
    val peerName: String,
    /** 目标客户端名（发起连接用的 `client_name`；被控会话为空串）。 */
    val peerClient: String,
    /** 被控端平台标识（`macos` / `windows` / `linux` …；未知为空串）。快捷键据此选 ⌘ 还是 Ctrl。 */
    val platform: String = "",
    /** `"controller"`（控制端）或 `"controlled"`。 */
    val role: String,
    /** `"control"` / `"view_only"` / `"file_transfer"`；未知为 null。 */
    val mode: String?,
    /** `"negotiating"` / `"connecting"` / `"active"` / `"ended"`。 */
    val state: String,
    val startedAtMs: Long,
    /** 最近实测延迟（毫秒）；无样本为 null。 */
    val latencyMs: Int?,
    /** 数据面路径 `"direct"` / `"relay"` / `"punch"`；未建立数据面为 null。 */
    val transport: String?,
    /** 是否为当前焦点会话。 */
    val focused: Boolean,
) {
    /** 展示名：优先对端展示名，空则回落到目标客户端名 / 会话 ID。 */
    val label: String
        get() = peerName.ifBlank { peerClient.ifBlank { sessionId } }

    /** 数据面已建立。 */
    val isActive: Boolean
        get() = state == "active"

    /** 等待被控端确认 / 正在建立数据面。 */
    val isPending: Boolean
        get() = state == "negotiating" || state == "connecting"
}

/** `onDisplays` 里的一个显示器。 */
data class RemoteDisplay(
    val id: Int,
    val width: Int,
    val height: Int,
    val primary: Boolean,
) {
    val label: String
        get() {
            val size = if (width > 0 && height > 0) " · ${width}×${height}" else ""
            val suffix = if (primary) "（主）" else ""
            return "显示器 ${id + 1}$size$suffix"
        }
}

/**
 * 控制通道 + 远程会话的聚合状态（契约 §5 的最小字段集）。
 *
 * 所有字段都有默认值，Rust 侧新增/缺失字段不会让解析失败。
 */
data class ControllerState(
    val connection: String = "idle",
    val session: String = "none",
    val target: String? = null,
    val reason: String? = null,
    val error: String? = null,
    val remoteWidth: Int = 0,
    val remoteHeight: Int = 0,
    val display: Int = 0,
    /** 实测上屏更新帧率（解码整帧 + 已应用补丁批，帧/秒）；不是控制器设置的帧率上限。 */
    val fps: Int = 0,
    /** 控制器设置的帧率上限（30 / 60）；与实测 [fps] 区分，用于工具条选中态同步。 */
    val targetFps: Int? = null,
    val kbps: Int = 0,
    val path: String? = null,
    val audioAvailable: Boolean = false,
    val latencyMs: Int? = null,
    val peers: List<PeerInfo> = emptyList(),
    /** 焦点会话 ID（状态 JSON 的 `session_id`；无会话为 null）。 */
    val sessionId: String? = null,
    /** 全部活动会话摘要（按建立时间升序；多开切换条/切换面板用）。 */
    val sessions: List<RemoteSession> = emptyList(),
    val quality: String? = null,
    val codec: String? = null,
    val capability: Boolean? = null,
    // ── 压测监控（控制器侧；无样本时为 null） ─────────────────────────────
    val decodeMs: Int? = null,
    val e2eMs: Int? = null,
    val decodeFrames: Int? = null,
    val presentMs: Int? = null,
    val jitterMs: Int? = null,
    val decodeDropped: Int? = null,
    val decodePackets: Int? = null,
    val decodePatches: Int? = null,
    val decodeBacklog: Int? = null,
    val decodeHardware: Boolean? = null,
    val decodeBackend: String? = null,
    // ── 压测监控（被控端编码侧） ────────────────────────────────────────
    val encodeWidth: Int = 0,
    val encodeHeight: Int = 0,
    val encodeMs: Int? = null,
    val captureUs: Int? = null,
    val encodeFps: Int? = null,
    val encodeKbps: Int? = null,
    val keyframes: Int? = null,
    val idrBytes: Long? = null,
    val changedPermille: Int? = null,
    // ── 可靠层（仅 UDP 打洞路径） ──────────────────────────────────────
    val transportRto: Int? = null,
    val transportFastRetransmit: Int? = null,
    val transportOutOfOrder: Int? = null,
    // ── 被控端整机遥测（HostStats） ──────────────────────────────────────
    val hostCapture: String? = null,
    val hostEncoder: String? = null,
    val hostGpuCapture: Boolean? = null,
    val hostGpuEncode: Boolean? = null,
    val hostNative: Boolean? = null,
    val hostCaptureUs: Int? = null,
    val hostEncodeMs: Int? = null,
    val hostFps: Int? = null,
    val hostSentKbps: Int? = null,
    val hostBitrateKbps: Int? = null,
    val hostSkipped: Int? = null,
    val hostKeyframes: Int? = null,
    val hostIdrBytes: Long? = null,
    val hostChangedPermille: Int? = null,
    val hostPatchMode: Boolean? = null,
    val hostOutQueueDepth: Int? = null,
    val hostOutQueueSkips: Int? = null,
    val hostDisplayWidth: Int = 0,
    val hostDisplayHeight: Int = 0,
    val hostEncodeWidth: Int = 0,
    val hostEncodeHeight: Int = 0,
    // ── 会话模式与文件传输（契约 §5） ─────────────────────────────────────
    /** 当前会话模式："control" / "view_only" / "file_transfer"；无活跃会话为 null。 */
    val mode: String? = null,
    /** 文件浏览器当前虚拟路径（默认空串 = 根目录）。 */
    val remoteDir: String = "",
    val remoteEntries: List<RemoteFileEntry> = emptyList(),
    val transfers: List<RemoteTransfer> = emptyList(),
    /** 最近一次传输结果提示（成功落盘 / 远端路径或失败原因）。 */
    val transferNote: String? = null,
) {
    /** 会话已建立、应当进入画面页。 */
    val isActiveSession: Boolean
        get() = session == "active"

    /** 等待被控端确认 / 正在建立数据面（仍停在设备列表页显示进度）。 */
    val isPendingSession: Boolean
        get() = session == "awaiting_approval" || session == "connecting"

    /** 当前焦点会话摘要（`sessions` 中 `focused == true` 的一条，兜底按 [sessionId] 匹配）。 */
    val focusedSession: RemoteSession?
        get() = sessions.firstOrNull { it.focused }
            ?: sessions.firstOrNull { it.sessionId == sessionId }

    /**
     * 焦点会话是否已建立（进入会话页的条件）。
     *
     * 顶层 `session` 仍是焦点会话阶段；多开时以 `sessions` 里的焦点摘要兜底，避免
     * 两条路径短暂不同步时从会话页掉回设备页。
     */
    val isFocusedSessionActive: Boolean
        get() = session == "active" || sessions.any { it.focused && it.state == "active" }

    /**
     * 取某台在线设备当前的活动会话（设备行显示「切换 / 断开」入口用）。
     *
     * 同一台设备可能被开了多条会话：优先焦点那条，否则取最早建立的一条。
     */
    fun sessionForClient(clientName: String): RemoteSession? {
        if (clientName.isBlank()) return null
        val matched = sessions.filter { it.peerClient == clientName }
        return matched.firstOrNull { it.focused } ?: matched.firstOrNull()
    }
}

/** 状态 JSON 解析（容错：坏 JSON 返回上一次的状态）。 */
object StateParser {
    fun parse(json: String, previous: ControllerState): ControllerState {
        val obj = try {
            JSONObject(json)
        } catch (_: Exception) {
            return previous
        }
        val sessionId = obj.nullableString("session_id", previous.sessionId)
        val sessions = obj.arrayOrNull("sessions")?.let { array ->
            val parsed = parseSessions(array)
            // 容错：旧/缺字段的 JSON 没带 focused 标记时，用顶层 session_id 标出焦点摘要。
            if (parsed.none { it.focused } && sessionId != null) {
                parsed.map { if (it.sessionId == sessionId) it.copy(focused = true) else it }
            } else {
                parsed
            }
        } ?: previous.sessions
        return ControllerState(
            connection = obj.stringOr("connection", previous.connection),
            session = obj.stringOr("session", previous.session),
            target = obj.nullableString("target", previous.target),
            reason = obj.nullableString("reason", previous.reason),
            error = obj.nullableString("error", previous.error),
            remoteWidth = obj.intOr("remote_width", previous.remoteWidth),
            remoteHeight = obj.intOr("remote_height", previous.remoteHeight),
            display = obj.intOr("display", previous.display),
            fps = obj.intOr("fps", previous.fps),
            targetFps = obj.nullableInt("target_fps", previous.targetFps),
            kbps = obj.intOr("kbps", previous.kbps),
            path = obj.nullableString("path", previous.path),
            audioAvailable = obj.boolOr("audio_available", previous.audioAvailable),
            latencyMs = obj.nullableInt("latency_ms", previous.latencyMs),
            peers = obj.arrayOrNull("peers")?.let(::parsePeers) ?: previous.peers,
            sessionId = sessionId,
            sessions = sessions,
            quality = obj.nullableString("quality", previous.quality),
            codec = obj.nullableString("codec", previous.codec),
            capability = obj.nullableBoolean("capability", previous.capability),
            decodeMs = obj.nullableInt("decode_ms", previous.decodeMs),
            e2eMs = obj.nullableInt("e2e_ms", previous.e2eMs),
            decodeFrames = obj.nullableInt("decode_frames", previous.decodeFrames),
            presentMs = obj.nullableInt("present_ms", previous.presentMs),
            jitterMs = obj.nullableInt("jitter_ms", previous.jitterMs),
            decodeDropped = obj.nullableInt("decode_dropped", previous.decodeDropped),
            decodePackets = obj.nullableInt("decode_packets", previous.decodePackets),
            decodePatches = obj.nullableInt("decode_patches", previous.decodePatches),
            decodeBacklog = obj.nullableInt("decode_backlog", previous.decodeBacklog),
            decodeHardware = obj.nullableBoolean("decode_hardware", previous.decodeHardware),
            decodeBackend = obj.nullableString("decode_backend", previous.decodeBackend),
            encodeWidth = obj.intOr("encode_width", previous.encodeWidth),
            encodeHeight = obj.intOr("encode_height", previous.encodeHeight),
            encodeMs = obj.nullableInt("encode_ms", previous.encodeMs),
            captureUs = obj.nullableInt("capture_us", previous.captureUs),
            encodeFps = obj.nullableInt("encode_fps", previous.encodeFps),
            encodeKbps = obj.nullableInt("encode_kbps", previous.encodeKbps),
            keyframes = obj.nullableInt("keyframes", previous.keyframes),
            idrBytes = obj.nullableLong("idr_bytes", previous.idrBytes),
            changedPermille = obj.nullableInt("changed_permille", previous.changedPermille),
            transportRto = obj.nullableInt("transport_rto", previous.transportRto),
            transportFastRetransmit = obj.nullableInt(
                "transport_fast_retransmit",
                previous.transportFastRetransmit,
            ),
            transportOutOfOrder = obj.nullableInt("transport_out_of_order", previous.transportOutOfOrder),
            hostCapture = obj.nullableString("host_capture", previous.hostCapture),
            hostEncoder = obj.nullableString("host_encoder", previous.hostEncoder),
            hostGpuCapture = obj.nullableBoolean("host_gpu_capture", previous.hostGpuCapture),
            hostGpuEncode = obj.nullableBoolean("host_gpu_encode", previous.hostGpuEncode),
            hostNative = obj.nullableBoolean("host_native", previous.hostNative),
            hostCaptureUs = obj.nullableInt("host_capture_us", previous.hostCaptureUs),
            hostEncodeMs = obj.nullableInt("host_encode_ms", previous.hostEncodeMs),
            hostFps = obj.nullableInt("host_fps", previous.hostFps),
            hostSentKbps = obj.nullableInt("host_sent_kbps", previous.hostSentKbps),
            hostBitrateKbps = obj.nullableInt("host_bitrate_kbps", previous.hostBitrateKbps),
            hostSkipped = obj.nullableInt("host_skipped", previous.hostSkipped),
            hostKeyframes = obj.nullableInt("host_keyframes", previous.hostKeyframes),
            hostIdrBytes = obj.nullableLong("host_idr_bytes", previous.hostIdrBytes),
            hostChangedPermille = obj.nullableInt(
                "host_changed_permille",
                previous.hostChangedPermille,
            ),
            hostPatchMode = obj.nullableBoolean("host_patch_mode", previous.hostPatchMode),
            hostOutQueueDepth = obj.nullableInt("host_out_queue_depth", previous.hostOutQueueDepth),
            hostOutQueueSkips = obj.nullableInt("host_out_queue_skips", previous.hostOutQueueSkips),
            hostDisplayWidth = obj.intOr("host_display_width", previous.hostDisplayWidth),
            hostDisplayHeight = obj.intOr("host_display_height", previous.hostDisplayHeight),
            hostEncodeWidth = obj.intOr("host_encode_width", previous.hostEncodeWidth),
            hostEncodeHeight = obj.intOr("host_encode_height", previous.hostEncodeHeight),
            mode = obj.nullableString("mode", previous.mode)?.lowercase(),
            remoteDir = obj.presentString("remote_dir", previous.remoteDir),
            remoteEntries = obj.arrayOrNull("remote_entries")?.let(::parseRemoteEntries)
                ?: previous.remoteEntries,
            transfers = obj.arrayOrNull("transfers")?.let(::parseTransfers)
                ?: previous.transfers,
            transferNote = obj.nullableString("transfer_note", previous.transferNote),
        )
    }

    /** `remote_entries`：缺失 / 非法元素跳过，全部非法时返回空列表（视为空目录）。 */
    fun parseRemoteEntries(array: JSONArray): List<RemoteFileEntry> = buildList {
        for (i in 0 until array.length()) {
            val o = array.optJSONObject(i) ?: continue
            val name = o.firstString("name") ?: ""
            val path = o.firstString("path") ?: ""
            if (name.isBlank() && path.isBlank()) continue
            add(
                RemoteFileEntry(
                    name = name.ifBlank { path.substringAfterLast('/').substringAfterLast('\\') },
                    path = path,
                    isDir = o.optBoolean("is_dir", o.optBoolean("isDir", false)),
                    size = o.optLongOr("size", 0L).coerceAtLeast(0L),
                ),
            )
        }
    }

    /** `transfers`：缺失 / 非法元素跳过；`id` 负数或名称空白均视为非法。 */
    fun parseTransfers(array: JSONArray): List<RemoteTransfer> = buildList {
        for (i in 0 until array.length()) {
            val o = array.optJSONObject(i) ?: continue
            val id = o.optLongOr("id", -1L)
            val name = o.firstString("name") ?: ""
            if (id < 0L || name.isBlank()) continue
            add(
                RemoteTransfer(
                    id = id,
                    name = name,
                    direction = (o.firstString("direction") ?: "download").lowercase(),
                    done = o.optLongOr("done", 0L).coerceAtLeast(0L),
                    total = o.optLongOr("total", 0L).coerceAtLeast(0L),
                ),
            )
        }
    }

    /**
     * `sessions`：全部活动会话摘要；缺失 / 非法元素跳过，`session_id` 空白视为非法。
     * 字段名同时接受 snake_case 与 camelCase，`mode`/`state`/`transport` 统一转小写。
     */
    fun parseSessions(array: JSONArray): List<RemoteSession> = buildList {
        for (i in 0 until array.length()) {
            val o = array.optJSONObject(i) ?: continue
            val sessionId = o.firstString("session_id", "sessionId") ?: continue
            add(
                RemoteSession(
                    sessionId = sessionId,
                    peerName = o.firstString("peer_name", "peerName").orEmpty(),
                    peerClient = o.firstString("peer_client", "peerClient").orEmpty(),
                    platform = o.firstString("peer_platform", "peerPlatform", "platform", "os")
                        .orEmpty(),
                    role = o.firstString("role")?.lowercase() ?: "controller",
                    mode = o.firstString("mode", "session_mode", "sessionMode")?.lowercase(),
                    state = o.firstString("state", "session_state", "sessionState")?.lowercase()
                        ?: "unknown",
                    startedAtMs = o.optLongOr("started_at_ms", o.optLongOr("startedAtMs", 0L)),
                    latencyMs = o.nullableInt("latency_ms", o.nullableInt("latencyMs", null)),
                    transport = o.firstString("transport", "transport_path", "transportPath")
                        ?.lowercase(),
                    focused = o.boolOr("focused", false),
                ),
            )
        }
    }

    fun parsePeers(array: JSONArray): List<PeerInfo> = buildList {
        for (i in 0 until array.length()) {
            val o = array.optJSONObject(i) ?: continue
            val clientName = o.firstString("client_name", "clientName", "name").orEmpty()
            val displayName = o.firstString("display_name", "displayName").orEmpty()
            if (clientName.isBlank() && displayName.isBlank()) continue
            add(
                PeerInfo(
                    clientName = clientName.ifBlank { displayName },
                    displayName = displayName,
                    platform = o.firstString("platform", "os").orEmpty(),
                    displays = o.firstInt("displays", "display_count", "displayCount") ?: 1,
                ),
            )
        }
    }

    fun parseDisplays(json: String): List<RemoteDisplay> {
        val array = try {
            JSONArray(json)
        } catch (_: Exception) {
            return emptyList()
        }
        return buildList {
            for (i in 0 until array.length()) {
                val o = array.optJSONObject(i) ?: continue
                add(
                    RemoteDisplay(
                        id = o.firstInt("id", "index", "display") ?: i,
                        width = o.firstInt("width", "w") ?: 0,
                        height = o.firstInt("height", "h") ?: 0,
                        primary = o.optBoolean("primary", i == 0),
                    ),
                )
            }
        }
    }
}

private fun JSONObject.stringOr(key: String, fallback: String): String {
    if (!has(key) || isNull(key)) return fallback
    val value = optString(key)
    return value.ifBlank { fallback }
}

private fun JSONObject.nullableString(key: String, fallback: String?): String? {
    if (!has(key)) return fallback
    if (isNull(key)) return null
    return optString(key).ifBlank { null }
}

/** 字段存在且非空串时返回原值（空串也是合法值，例如根目录 `remote_dir: ""`）。 */
private fun JSONObject.presentString(key: String, fallback: String): String {
    if (!has(key) || isNull(key)) return fallback
    return optString(key)
}

/** 数字字段（容忍数字以字符串形式给出）；非法值回退。 */
private fun JSONObject.optLongOr(key: String, fallback: Long): Long {
    if (!has(key) || isNull(key)) return fallback
    val raw = opt(key)
    if (raw is Number) return raw.toLong()
    if (raw is String) raw.trim().toLongOrNull()?.let { return it }
    return fallback
}

private fun JSONObject.intOr(key: String, fallback: Int): Int {
    if (!has(key) || isNull(key)) return fallback
    return optInt(key, fallback)
}

private fun JSONObject.nullableInt(key: String, fallback: Int?): Int? {
    if (!has(key)) return fallback
    if (isNull(key)) return null
    return optInt(key, fallback ?: 0)
}

private fun JSONObject.nullableLong(key: String, fallback: Long?): Long? {
    if (!has(key)) return fallback
    if (isNull(key)) return null
    return optLong(key, fallback ?: 0L)
}

private fun JSONObject.boolOr(key: String, fallback: Boolean): Boolean {
    if (!has(key) || isNull(key)) return fallback
    return optBoolean(key, fallback)
}

private fun JSONObject.nullableBoolean(key: String, fallback: Boolean?): Boolean? {
    if (!has(key)) return fallback
    if (isNull(key)) return null
    return optBoolean(key, fallback ?: false)
}

private fun JSONObject.arrayOrNull(key: String): JSONArray? {
    if (!has(key) || isNull(key)) return null
    return optJSONArray(key)
}

private fun JSONObject.firstString(vararg keys: String): String? {
    for (key in keys) {
        if (!has(key) || isNull(key)) continue
        val value = optString(key)
        if (value.isNotBlank()) return value
    }
    return null
}

private fun JSONObject.firstInt(vararg keys: String): Int? {
    for (key in keys) {
        if (!has(key) || isNull(key)) continue
        if (opt(key) is Number) return optInt(key)
    }
    return null
}
