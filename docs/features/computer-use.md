# Computer use

Bots with **Use the computer** on get the built-in `computer` MCP server (`codync-host mcp computer`, `host/src/mcp.rs`). The host lists its tools for the requesting bot and runs every call (`computerTools`, `computerCall`, loopback only), so Codync's rules apply whatever the harness:

- One bot at a time. While a phone has taken over Remote screen, bots may only use tools that look.
- `type_login` types a saved login only into its own site or app, and a password only into a password field. The agent never sees the value.
- The harness's own approval rules still apply to each call.

## Visual test routing

A Bot first uses the visual tools available in its own agent when they can perform the required steps on the requested target with the user's authorization. Use Codync's isolated executor when the agent lacks a required capability or the user explicitly asks for a worktree sandbox or an in-chat browser preview. For other targets, the regular Codync desktop tools are available when their capabilities and existing permissions cover the request. The fallback first uses controls and state. When pixels are required and the agent cannot inspect them, it saves the evidence in the original chat with **Needs confirmation**. A denied permission must be reported through the original route.

For local web tests, a Codex Bot with **Use the computer** enabled defaults to its native Computer Use in a dedicated Chrome window when available and authorized. It verifies the requested address before interacting. The ACP session uses Chrome directly. If native background interaction is unavailable and foreground input would be required, the Bot reports the blocker. Explicit route requests and existing permissions still apply.

## Background tests of native macOS windows

Open a dedicated test instance with isolated test data and ask the bot to test that window in the background. The bot identifies the exact process and window, then starts a native visual test with the required checks. Each check has 45 seconds, including observation after input. A check that requires input allows one click or key press and must be confirmed from fresh window state or independent app evidence. A stale window or missed deadline ends the test as blocked and posts the step and available evidence to the original chat. The native route never requests foreground input.

## Tests in a registered macOS worktree

The local operator [registers a managed worktree](../guides/dev-app.md#worktree-sandboxes) and asks a computer-enabled Bot to use the isolated Codync worktree sandbox in chat, and provides its ID. `start_visual_test`, `look_visual_test`, `act_visual_test` and `end_visual_test` use a background Codync Dev instance in that worktree. Control assertions are text. When visual review is required and the model's image delivery is unverified, the Bot's chat receives the screenshot and a **Needs confirmation** result. Stopping the Bot also stops its test.

## Tests of a local development server

The same four tools accept a `devServerId` from the Bot's registered [development servers](dev-servers.md#ui). The desktop app on the same computer runs the isolated page. Open the preview in chat to watch the same page or stop the test. A stopped or disconnected executor invalidates subsequent input. Current model image delivery is enabled only for an adapter and model combination with verified MCP image delivery.

## Codex App visual tests on macOS

A bot configured for Codex with **Use the computer** enabled gets `run_visual_test` for explicit delegation. When a user requests that route and the ChatGPT desktop app is installed on the Host Mac, the Host submits the complete test in a local Codex chat using Codync Screen's Accessibility grant. The app uses its own Computer Use or built-in Browser and returns the verdict and a screenshot. The Host posts the verdict and screenshot as a message and a file in the chat that requested the test, including group chats.

If the Host confirms the desktop app is missing, it returns a fallback result so the Bot can follow the normal visual test routing. A failed app launch, denied permissions, or a missing report shows as blocked. The App can display its own prompts for sign-in, app access, or approvals. The Host waits a little over three minutes after submission for the report. If you stop the turn, take over from your phone, or turn off the remote screen, the Host withdraws the test’s permission to continue. The test prompt tells the App to check that signal between actions. An action already underway can finish, and you can stop the run directly from the App’s test chat. The same applies if the check outlasts the report window.

## Computer access setup

Desktop onboarding includes **Computer access**, also available from **Settings → Computer access** and the tray's **Set up computer access…** action. Users can choose **Set up later** and keep using chat. Setup choices stay on this installation.

The desktop setup uses a compact device header and one outlined permission group, matching the toolbar and composer outlines. Rows distinguish ready, current and waiting steps; host and setup errors appear before the checklist. This requested outline is an exception to the default borderless filled-card rule. The shared Electron layout applies to macOS, Linux and Windows. iOS and terminal retain their existing status and setup guidance: neither runs this local graphical permission onboarding, so their layout is unaffected.

- macOS: explicitly enable the background helper, then request Screen Recording and computer control. Depending on macOS, control is listed as **Device Control and Data Access** or **Accessibility**. Setup identifies the exact helper name. Codync Screen includes the Codync icon for system permission lists. A fresh installation registers the helper only when enabled; existing registrations are maintained across updates.
- Opening setup, starting the macOS helper and returning from System Settings only check grants. Native prompts require an explicit setup action through local-only `requestScreenPermission`. The helper refuses to start the embedded driver until both grants are present. Newly granted screen recording triggers the existing helper restart mechanism.
- macOS screen recording requests run in a fresh helper process so that repair can ask again after resetting the grant. If macOS shows a recording prompt, its **Open System Settings** button can create the app's entry. Codync leaves the prompt visible and offers manual Settings navigation if needed.
- Linux: setup opens the system screen-sharing portal for a display, mouse and keyboard. Helper startup never opens a chooser. The session survives host reconnections; after the helper itself restarts, reopen setup to restore sharing explicitly. Denied or partial grants can be retried.
- Windows: computer-use bots need no macOS-style grants. Setup explains that phone screen viewing is not yet supported.
- iPhone: pair through QR / Ask Access, with no SSH configuration. The viewer explains missing permissions and points to setup on the computer. Capture-only access allows viewing; takeover remains disabled until input is allowed, and revoking input exits takeover.
- Terminal UI: the bot editor shows current helper/permission status and points to **Computer access**. System Settings, background-service registration and portal choosers require the graphical desktop, so the terminal does not issue those prompts. Status follows host events.

Desktop setup polls read-only status while open and checks again on focus. Opening Settings never counts as a grant. Failures retain retry and Settings actions; completion requires actual platform-specific status. Skipping grants no permissions. Older clients ignore the additive `permissionApp` status field.

## The driver

The tools come from [cua-driver](https://github.com/trycua/cua) (MIT), which works on apps in the background: by accessibility element where it can (`element_token` from `get_window_state`), by pixels posted to the app otherwise, and in the foreground only when a call asks for `delivery_mode: "foreground"`. The user's cursor and front app stay theirs.

`host/src/screen/cua.rs` owns it. One daemon serves every bot, started on first use and stopped with whoever started it (`CUA_DRIVER_PARENT_LIVENESS_STDIN`: its stdin closes when the parent ends, crash included). Requests use its line protocol on a private socket (Windows: a random named pipe), with the session `codync-<bot>`. Telemetry and update checks are off.

| | Who starts the driver | Permissions |
| --- | --- | --- |
| macOS | Codync Screen (`apps/screen-macos/Driver.swift`, `driver` request), spawned directly with `CUA_DRIVER_EMBEDDED=1` | Codync Screen's Accessibility and Screen Recording grants: macOS attributes the child to it, so the user grants nothing new and the driver never prompts |
| Windows | The host, from beside `codync-host.exe` | None; windows running as administrator are out of reach |
| Linux X11, Sway | The host, from beside `codync-host` (`DISPLAY` filled in when the service has none; Sway gets `CUA_DRIVER_RS_ENABLE_WAYLAND=1`) | None |
| Linux GNOME, KDE, other Wayland | Not used: bots get Codync Screen's portal tools instead (`helper_tools.rs`: screenshot, click, type… on screenshot pixels) | The Remote screen portal grant |

On macOS, windows on another Space have no accessibility tree, so background actions there are refused; the driver says so and suggests `delivery_mode: "foreground"`.

Computer use needs Remote screen on where Codync Screen takes part (macOS, Linux); on Windows it is always available. The host's screen state says which (`computerUse`), and the bot editor's toggle explains it.

## Tools

The host offers 16 driver tools (`packaging/cua-driver/tools.mjs` lists them): `list_apps`, `list_windows`, `get_window_state`, `get_desktop_state`, `zoom`, `launch_app`, `click`, `double_click`, `right_click`, `drag`, `scroll`, `type_text`, `press_key`, `hotkey`, `set_value`, `invoke_menu`, plus `type_login` (not on Windows yet). Left out: `bring_to_front` and `kill_app` (they take over or end the user's apps), `clipboard_read`, the `browser_*` tools (each browser asks for Automation separately), and the driver's configuration, recording and session tools.

Descriptions come from the running driver, so they match the platform; when it can't start, the host lists the copy in `host/src/screen/cua_tools.json` and each call explains why it failed. Results pass through as MCP content. When the text is only a summary, the structured data follows as JSON; window snapshots add how to spell element tokens (`<snapshot_id>:<index>`).

`type_login {login, field, pid?}`: Codync Screen reads the focused control of that app (`focusedField`: app, page URL, secure field), the host checks it against the login, then types through the driver into that app in the background (macOS) or into the checked active window (Linux). The driver's reply is not passed on.

## Packaging

`packaging/cua-driver/driver.json` pins the release and the SHA-256 of each archive; `fetch.mjs <target> <dir>` downloads, checks and copies the executables with `cua-driver.LICENSE`:

- macOS: the `Screen` target's *Embed cua-driver* build phase puts it in `CodyncScreen.app/Contents/Helpers/`. electron-builder leaves its Developer ID signature alone (`mac.signIgnore`).
- Windows: `tools/native-host.mjs` puts `cua-driver.exe` and `cua-driver-uia.exe` next to the host in `resources/`.
- Linux: the host release archive carries `cua-driver` (needs libX11, libXi and libxkbcommon); `install.sh`, Homebrew and `codync-host update` put it next to the host.

Updating the driver: change `driver.json` (version, tag, assets and sums from the release's `SHA256SUMS`), run `node packaging/cua-driver/tools.mjs <path to the new cua-driver>`, check the tool list diff, and run the checks below.

## Verification

- Host: `cargo test` covers the tool list, result shaping, the line protocol and takeover.
- macOS: with a fresh build, ask a computer-use bot to read a background app's window and click a control in it. The front app must not change and macOS must not ask for any new permission. Take over from the phone mid-task: actions stop, looking still works.
- Windows and Linux X11: the same task; Linux GNOME still gets the portal tools.
- `type_login` into a test site's password field, and a refusal for the wrong site or a non-password field.
