import AppKit
import ApplicationServices

/// What `type_login` needs to know about the field it would type into.
@MainActor
enum AXTree {
    /// The focused control of app `pid` (the frontmost app by default): whether it's a password
    /// field, and the URL of the web page it sits in (if any), so the host types a login only
    /// where it belongs. An app keeps its focused control while in the background.
    static func focusedField(pid: pid_t?) throws -> [String: Any] {
        guard AXIsProcessTrusted() else {
            throw HelperError("Codync Screen isn't allowed to read the screen's controls yet. Allow it under Privacy & Security → Accessibility.")
        }
        let app = pid.flatMap { NSRunningApplication(processIdentifier: $0) } ?? NSWorkspace.shared.frontmostApplication
        guard let app else { throw HelperError(pid == nil ? "No app is in front." : "No app is running with pid \(pid ?? 0).") }
        let root = AXUIElementCreateApplication(app.processIdentifier)
        AXUIElementSetMessagingTimeout(root, 1)
        // Chromium only exposes web content to assistive apps that ask for it.
        AXUIElementSetAttributeValue(root, "AXManualAccessibility" as CFString, kCFBooleanTrue)
        var out: [String: Any] = ["app": app.localizedName ?? "", "pid": Int(app.processIdentifier), "secure": false]
        guard let focused: AXUIElement = attribute(root, kAXFocusedUIElementAttribute) else { return out }
        let role: String? = attribute(focused, kAXRoleAttribute)
        let subrole: String? = attribute(focused, kAXSubroleAttribute)
        out["secure"] = role == "AXSecureTextField" || subrole == kAXSecureTextFieldSubrole
        var el = focused
        for _ in 0..<60 {
            if (attribute(el, kAXRoleAttribute) as String?) == "AXWebArea" {
                if let url: URL = attribute(el, "AXURL") { out["url"] = url.absoluteString }
                break
            }
            guard let parent: AXUIElement = attribute(el, kAXParentAttribute) else { break }
            el = parent
        }
        return out
    }

    /// 打开独立 Codex 草稿，仅在焦点和正文都匹配本次请求时提交一次。
    static func submitCodexTest(prompt: String, folder: String, activePath: String) async throws {
        let bundle = "com.openai.codex"
        guard AXIsProcessTrusted() else {
            throw HelperError("Allow Codync Screen under Privacy & Security → Accessibility to submit the visual test.")
        }
        guard let appURL = NSWorkspace.shared.urlForApplication(withBundleIdentifier: bundle) else {
            throw HelperError("The ChatGPT desktop app disappeared before the test could start.")
        }
        var link = URLComponents()
        link.scheme = "codex"
        link.host = "new"
        link.queryItems = [URLQueryItem(name: "prompt", value: prompt), URLQueryItem(name: "path", value: folder)]
        guard let url = link.url else { throw HelperError("Could not build the Codex visual test link.") }
        let deadline = ContinuousClock.now + .seconds(10)
        let configuration = NSWorkspace.OpenConfiguration()
        configuration.activates = true
        let app = try await NSWorkspace.shared.open([url], withApplicationAt: appURL, configuration: configuration)
        let root = AXUIElementCreateApplication(app.processIdentifier)
        AXUIElementSetMessagingTimeout(root, 0.3)
        AXUIElementSetAttributeValue(root, "AXManualAccessibility" as CFString, kCFBooleanTrue)
        for _ in 0..<25 {
            try await Task.sleep(for: .milliseconds(200))
            // 只向通过正文与焦点复查的 App 进程发送回车，过期请求不提交。
            guard ContinuousClock.now < deadline else {
                throw HelperError("The ChatGPT desktop app did not open the visual test draft in time.")
            }
            guard let field = codexDraft(in: root, prompt: prompt) else { continue }
            AXUIElementSetAttributeValue(field, kAXFocusedAttribute as CFString, kCFBooleanTrue)
            guard let focused: AXUIElement = attribute(root, kAXFocusedUIElementAttribute),
                  CFEqual(focused, field),
                  (attribute(focused, kAXValueAttribute) as String?)?.trimmingCharacters(in: .newlines) == prompt
            else { continue }
            guard FileManager.default.fileExists(atPath: activePath) else {
                throw HelperError("Codync cancelled the visual test before submission.")
            }
            guard let down = CGEvent(keyboardEventSource: nil, virtualKey: 36, keyDown: true),
                  let up = CGEvent(keyboardEventSource: nil, virtualKey: 36, keyDown: false)
            else { throw HelperError("Could not submit the Codex visual test draft.") }
            down.postToPid(app.processIdentifier)
            up.postToPid(app.processIdentifier)
            // 发送回车后不重试，避免 App 较慢时重复启动任务。
            for _ in 0..<15 {
                try await Task.sleep(for: .milliseconds(200))
                guard !app.isTerminated else { throw HelperError("The ChatGPT desktop app exited during submission.") }
                if (attribute(field, kAXValueAttribute) as String?)?.trimmingCharacters(in: .newlines) != prompt {
                    return
                }
            }
            throw HelperError("The ChatGPT desktop app kept the draft open. Check its sign-in, model and Computer Use settings.")
        }
        throw HelperError("The ChatGPT desktop app did not focus the visual test draft.")
    }

    /// 只在 App 自己的焦点窗口找完整正文，避免误提交其它聊天中的草稿。
    private static func codexDraft(in root: AXUIElement, prompt: String) -> AXUIElement? {
        guard let window: AXUIElement = attribute(root, kAXFocusedWindowAttribute) else { return nil }
        var nodes = [window]
        var next = 0
        while next < nodes.count, next < 1000 {
            let node = nodes[next]
            next += 1
            if (attribute(node, kAXRoleAttribute) as String?) == kAXTextAreaRole,
               (attribute(node, kAXValueAttribute) as String?)?.trimmingCharacters(in: .newlines) == prompt {
                return node
            }
            nodes.append(contentsOf: (attribute(node, kAXChildrenAttribute) as [AXUIElement]?) ?? [])
        }
        return nil
    }

    private static func attribute<T>(_ el: AXUIElement, _ name: String) -> T? {
        var value: CFTypeRef?
        guard AXUIElementCopyAttributeValue(el, name as CFString, &value) == .success else { return nil }
        return value as? T
    }
}
