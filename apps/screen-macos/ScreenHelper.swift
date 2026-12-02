import AppKit
import ApplicationServices
import CoreGraphics
@preconcurrency import WebRTC

/// Serves the host's screen requests (see `host/src/screen/mod.rs` for the protocol).
@MainActor
final class ScreenHelper {
    private let link = HostLink()
    let input = InputInjector()
    private let driver = Driver()
    private var sessions: [String: Session] = [:]
    private let badge = ViewingBadge()
    private var lastStatus: [String: AnyHashable] = [:]

    init() {
        link.handler = { [unowned self] method, params in try await self.handle(method, params) }
        link.onConnect = { [unowned self] in
            // The host lost every session when we dropped.
            closeAll()
            lastStatus = [:]
            sendStatus()
        }
        link.onDisconnect = { [unowned self] in closeAll() }
        badge.onDisconnect = { [unowned self] in closeAll() }
    }

    /// 启动 Host 连接并监测授权变化，录屏授权生效后由 launchd 用新进程接管。
    func start() {
        let captureAtLaunch = CGPreflightScreenCaptureAccess()
        link.start()
        NotificationCenter.default.addObserver(forName: NSApplication.didChangeScreenParametersNotification, object: nil, queue: .main) { [weak self] _ in
            MainActor.assumeIsolated { self?.sendStatus() }
        }
        // Permission grants don't notify: poll, cheaply, and report changes.
        // 轮询只检查状态。用户显式请求授权时才调用会触发系统提示的接口。
        Task { [weak self] in
            while !Task.isCancelled {
                try? await Task.sleep(for: .seconds(3))
                self?.sendStatus()
                // A process keeps the screen-recording answer it saw at launch, so a grant made
                // while we run never shows up here. Ask a fresh process; once it's granted, quit
                // and let launchd (KeepAlive) start us again with capture working.
                if !captureAtLaunch, (try? await ScreenPermissions.captureProcess(.probe)) == true {
                    self?.closeAll()
                    exit(0)
                }
            }
        }
    }

    /// 处理 Host 的屏幕助手请求，授权请求返回前同步更新权限状态。
    private func handle(_ method: String, _ p: [String: Any]) async throws -> Any {
        switch method {
        case "requestPermission":
            guard let permission = p["permission"] as? String else { throw HelperError("permission is required") }
            try await ScreenPermissions.request(permission)
            sendStatus()
            return [String: Any]()
        case "answer":
            guard let id = p["session"] as? String, let sdp = p["sdp"] as? String else { throw HelperError("session and sdp are required") }
            if let s = sessions[id] { return ["sdp": try await s.answer(offer: sdp)] }
            let iceServers = (p["iceServers"] as? [[String: Any]] ?? []).compactMap { value -> RTCIceServer? in
                guard let urls = value["urls"] as? [String], !urls.isEmpty else { return nil }
                return RTCIceServer(urlStrings: urls, username: value["username"] as? String, credential: value["credential"] as? String)
            }
            let s = Session(id: id, display: display(p["display"]), helper: self, iceServers: iceServers,
                            maxBitrate: min(16_000_000, max(100_000, p["maxBitrateBps"] as? Int ?? 16_000_000)),
                            maxFramerate: min(60, max(1, p["maxFramerate"] as? Int ?? 60)), trickle: p["trickle"] as? Bool ?? false)
            sessions[id] = s
            do {
                let answer = try await s.answer(offer: sdp)
                badge.update(viewers: sessions.count)
                return ["sdp": answer]
            } catch {
                sessions[id] = nil
                s.close()
                throw error
            }
        case "candidate":
            guard let id = p["session"] as? String, let session = sessions[id],
                  let candidate = p["candidate"] as? [String: Any]
            else { throw HelperError("unknown screen session") }
            try await session.candidate(candidate)
            return [String: Any]()
        case "close":
            if let id = p["session"] as? String, let s = sessions.removeValue(forKey: id) {
                s.close()
                badge.update(viewers: sessions.count)
            }
            return [String: Any]()
        case "closeAll":
            closeAll()
            return [String: Any]()
        case "focusedField":
            return try AXTree.focusedField(pid: (p["pid"] as? NSNumber).map { pid_t($0.int32Value) })
        case "submitCodexTest":
            guard let prompt = p["prompt"] as? String, let folder = p["folder"] as? String,
                  let activePath = p["activePath"] as? String else {
                throw HelperError("The visual test draft or working folder is missing.")
            }
            try await AXTree.submitCodexTest(prompt: prompt, folder: folder, activePath: activePath)
            return [String: Any]()
        case "driver":
            guard CGPreflightScreenCaptureAccess(), AXIsProcessTrusted() else {
                throw HelperError("Set up Computer access in Codync → Settings on this computer first.")
            }
            return ["socket": try await driver.socket()]
        default:
            throw HelperError("unknown method \(method)")
        }
    }

    func candidate(session: String, candidate: [String: Any]) {
        guard sessions[session] != nil else { return }
        link.notify("candidate", ["session": session, "candidate": candidate])
    }

    func sessionConnected(_ session: Session) {
        guard sessions[session.id] === session else { return }
        link.notify("session", ["session": session.id, "state": "connected"])
    }

    func sessionEnded(_ id: String) {
        guard let s = sessions.removeValue(forKey: id) else { return }
        s.close()
        badge.update(viewers: sessions.count)
        link.notify("session", ["session": id, "state": "closed"])
    }

    private func closeAll() {
        for (id, s) in sessions {
            s.close()
            link.notify("session", ["session": id, "state": "closed"])
        }
        sessions = [:]
        badge.update(viewers: 0)
    }

    private func display(_ v: Any?) -> CGDirectDisplayID {
        (v as? NSNumber)?.uint32Value ?? CGMainDisplayID()
    }

    // MARK: status

    private func sendStatus() {
        var ids = [CGDirectDisplayID](repeating: 0, count: 16)
        var count: UInt32 = 0
        CGGetActiveDisplayList(UInt32(ids.count), &ids, &count)
        let main = CGMainDisplayID()
        let displays: [[String: AnyHashable]] = ids.prefix(Int(count)).map { id in
            let b = CGDisplayBounds(id)
            let name = NSScreen.screens.first { ($0.deviceDescription[NSDeviceDescriptionKey("NSScreenNumber")] as? NSNumber)?.uint32Value == id }?.localizedName
            return ["id": Int(id), "name": name ?? "Display", "width": b.width, "height": b.height, "main": id == main]
        }
        let status: [String: AnyHashable] = [
            "platform": "macos",
            "permissionApp": Bundle.main.object(forInfoDictionaryKey: "CFBundleDisplayName") as? String ?? "Codync Screen",
            "displays": displays,
            "capture": CGPreflightScreenCaptureAccess(),
            "trickle": true,
            "input": AXIsProcessTrusted(),
        ]
        guard status != lastStatus, link.isConnected else { return }
        lastStatus = status
        link.notify("status", status)
    }
}

@main
enum ScreenHelperMain {
    @MainActor static var helper: ScreenHelper?

    /// 运行一次性录屏权限操作或启动常驻的屏幕助手。
    @MainActor
    static func main() {
        switch CommandLine.arguments.dropFirst().first.flatMap(ScreenPermissions.CaptureAction.init(rawValue:)) {
        case .probe: exit(CGPreflightScreenCaptureAccess() ? 0 : 1)
        case .request: exit(CGRequestScreenCaptureAccess() ? 0 : 1)
        case nil: break
        }
        let app = NSApplication.shared
        app.setActivationPolicy(.accessory)
        let helper = ScreenHelper()
        Self.helper = helper
        helper.start()
        app.run()
    }
}
