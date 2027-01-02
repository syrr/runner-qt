#pragma once
#include <stddef.h>
#include <stdint.h>
#ifdef __cplusplus
extern "C" {
#endif

uint32_t rq_abi_version(void);
const char *rq_core_version(void);

/* Register the JSON event callback (called from core threads;
 * marshal to the UI thread yourself) and start the local
 * runnerd pipe. Delegate by default: remote nodes are
 * delegated through the local official runnerd (allowlisted
 * remote_* use-level ops only), and the GUI process holds
 * no account credential. The 本机 backend setting can
 * switch host "local" to runner-qt's own --daemon
 * (setBackend; default official, remote unchanged). The
 * own daemon can also enroll its own identity with the
 * hub when explicitly started (enrollment* commands;
 * default not enrolled, companion host default off).
 * Events are single JSON objects: settings{localEnabled,backend},
 * nodes{hosts,selfId,paired,username,localEnabled,remoteState,
 * remoteError}, enrollment{state,userCode?,verificationUri?,
 * verificationUriComplete?,account?,hostId?,origin?,
 * fingerprint?,activated?,paused?,error?} (never device
 * code/credential), hostState, overview, status, snapshot,
 * output, resized, closed, closing, result, error. */
typedef void (*rq_event_callback)(const char *json, void *ctx);
void rq_init(rq_event_callback callback, void *ctx);
int32_t rq_daemon_main(void);
int32_t rq_daemon_stop(void);

/* One JSON command object: {"cmd": "...", ...}. Commands:
 * refreshNodes, connect{host,name}, pair{host,name,pin},
 * openSession{host,session,cols,rows}, input{host,session,data},
 * resize/takeControl{host,session,cols,rows},
 * closeSession{host,session}, createChat{host,runtime?,cwd?,
 * cols,rows}, createShell{host,command?,cwd?,cols,rows},
 * archiveSession{host,session}, unarchiveSession{host,session},
 * deleteArchived{host,session}, renameChat{host,tab,name},
 * resumeSession{host,session,cols,rows}, markViewed{host,session},
 * setLocalEnabled{enabled}, setBackend{backend:"official"|"own"},
 * setLocalPalette{...}, enrollmentStatus,
 * enrollmentStart{origin?}, enrollmentCancel,
 * enrollmentConfirm{accept}, enrollmentPause{paused},
 * enrollmentSignOut (own-daemon identity registration;
 * routed to the own daemon regardless of backend).
 * Host "local" is the 本机 node: official backend = local
 * runnerd (connect-only named pipe, never takeover); own
 * backend = runner-qt --daemon (connect-or-spawn, sessions
 * survive GUI exit, never auto-stopped). Other hosts are
 * delegate computers reached through the official pipe.
 * Legacy companion commands (setDelegateEnabled,
 * setDirectEnabled, setManualEndpoint) are refused with
 * code "delegateOnly"; legacy enroll aliases
 * enrollmentStart. input data is base64 (legacy; prefer
 * rq_input). */
void rq_command(const char *json);

/* Input fast path (ABI 3): raw terminal input bytes for one
 * session -- no JSON/base64 bridge. host/session are
 * NUL-terminated UTF-8, data is len raw bytes (NULs allowed:
 * bracketed paste, Kitty sequences, IME commits). Adjacent
 * queued inputs for one session coalesce in the core; ordering
 * vs other commands is preserved. */
void rq_input(const char *host, const char *session,
              const unsigned char *data, size_t len);

#ifdef __cplusplus
}
#endif
