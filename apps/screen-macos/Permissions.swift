import AppKit
import ApplicationServices
import CoreGraphics

/// System prompts are explicit onboarding actions, never a side effect of launching the helper.
@MainActor
enum ScreenPermissions {
    enum CaptureAction: String {
        case probe = "--probe-capture"
        case request = "--request-capture"
    }

    /// 处理用户主动发起的授权，录屏请求使用新进程以重新读取重置后的系统状态。
    static func request(_ permission: String) async throws {
        switch permission {
        case "capture":
            _ = try await captureProcess(.request)
        case "input":
            if !AXIsProcessTrusted() {
                // The C global for this option is not available under Swift 6 concurrency.
                _ = AXIsProcessTrustedWithOptions(["AXTrustedCheckOptionPrompt": true] as CFDictionary)
            }
        default:
            throw HelperError("Unknown computer access permission.")
        }
    }

    /// 在独立进程中检查或请求录屏权限，避免沿用后台助手启动时缓存的结果。
    static func captureProcess(_ action: CaptureAction) async throws -> Bool {
        guard let executable = Bundle.main.executableURL else { throw HelperError("Screen helper executable is missing.") }
        let process = Process()
        process.executableURL = executable
        process.arguments = [action.rawValue]
        return try await withCheckedThrowingContinuation { continuation in
            // 只有正常退出的 0/1 表示授权结果，其他错误交给调用方处理。
            process.terminationHandler = { result in
                if result.terminationReason == .exit, (0...1).contains(result.terminationStatus) {
                    continuation.resume(returning: result.terminationStatus == 0)
                } else {
                    continuation.resume(throwing: HelperError("Screen permission process exited unexpectedly."))
                }
            }
            do { try process.run() } catch { continuation.resume(throwing: error) }
        }
    }
}
