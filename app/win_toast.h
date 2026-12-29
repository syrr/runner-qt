#pragma once
// Windows toast notifications for the unpackaged single exe.
//
// Identity: a Start Menu shortcut (RunnerQt.lnk) carrying
// System.AppUserModel.ID = kAppUserModelId, created / repaired
// automatically on startup (v0.21.0; no Settings button),
// plus SetCurrentProcessExplicitAppUserModelID. That shortcut is
// the ONLY shell state we write: no registry keys, no COM activator
// registration. Toasts therefore land in Action Center under
// "RunnerQt" and clicking one while the app runs fires the WinRT
// Activated event, which foregrounds the window and opens the
// session. If the app has exited, an Action Center click launches
// the exe through the shortcut with the launch string as a
// command-line argument; main() parses it (and forwards it
// through the single-instance pipe when already running), so
// the session opens either way.
//
// Implementation: raw WinRT COM (RoActivateInstance /
// RoGetActivationFactory + vtable slots) against combase, so the
// static Qt/MSVC build needs no C++/WinRT headers or extra DLLs.
// Every step reports its HRESULT; any failure returns false and the
// caller falls back to the tray balloon.
#include <QString>
#include <QStringList>
#include <functional>

namespace win_toast {

inline const char *appUserModelId() { return "syrr.RunnerQt2"; }

// IToastNotification vtable slot of add_Activated. IInspectable
// takes 0..5, then MIDL order: get_Content 6, get_ExpirationTime
// 7, put_ExpirationTime 8, add_Dismissed 9, remove_Dismissed 10,
// add_Activated 11 (#2: slot 6 was get_Content, so the click
// handler was passed as an out parameter and never subscribed).
inline constexpr int kSlotAddActivated = 11;

// IToastNotification2 vtable slots (IInspectable 0..5, then
// MIDL order: put_Tag 6, get_Tag 7, put_Group 8, get_Group 9,
// put_SuppressPopup 10, get_SuppressPopup 11). Verified against
// microsoft/windows-rs generated bindings.
inline constexpr int kSlotPutTag = 6;
inline constexpr int kSlotPutGroup = 8;

// Create/repair the Start Menu shortcut + set the process AUMID.
// Idempotent; safe to call on every startup. Returns true when the
// shortcut exists with the right target afterwards (non-Windows:
// false). *shortcutPath, if given, receives the .lnk path.
bool ensureIdentity(QString *shortcutPath = nullptr);

// Cheap half of ensureIdentity: set the process AUMID only (no
// shortcut file IO / COM). Startup calls this so taskbar
// grouping is right from the first window; the shortcut itself
// is ensured just after startup, off the ctor path (v0.21.0).
void setProcessAumid();

// True when the shortcut currently exists (Settings status line).
bool identityInstalled(QString *shortcutPath = nullptr);

// Last failure as "<stage> 0x<HR>" (empty after a success).
// The test-notification button surfaces this verbatim so one
// short report from the device names the failing layer
// (shortcut identity vs XML vs notifier vs Show).
QString lastError();

// Replacement tag for one toast from its session+kind keys:
// a single key is used verbatim, several are hashed (sorted,
// so order does not matter) to stay within the 64-char tag
// limit. Same tag+group replaces the previous toast in Action
// Center instead of stacking a duplicate (boss 2026-12-29).
QString toastTag(const QStringList &keys);

// Show one toast. `launch` is carried in the toast XML launch
// attribute ("host<US>session") for diagnostics; the click itself
// is delivered through onActivated (in-process Activated event).
// `sound=false` adds <audio silent="true"/>. `tag` (see
// toastTag) makes a repeat notification for the same
// session+kind replace the earlier one in Action Center;
// empty = no replacement identity. Returns false on any
// WinRT failure (caller falls back to tray balloon).
bool show(const QString &title, const QString &body, const QString &launch,
          bool sound, std::function<void()> onActivated,
          const QString &tag = QString());

// XML for one toast (pure; unit-tested on every platform).
// No appLogoOverride image (boss 2026-12-25: large icon in the
// message area unwanted); the small header icon comes from the
// shortcut identity -- fresh AUMID + versioned .ico file below
// bust the notification platform's per-AUMID icon cache that
// kept serving the pre-rebrand green tile.
QString toastXml(const QString &title, const QString &body,
                 const QString &launch, bool sound);

} // namespace win_toast
