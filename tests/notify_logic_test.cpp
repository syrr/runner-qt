// Logic test for app/notify_logic.h — notification transition
// detection: baseline, dedupe, suppression, priority, pruning.
#include <cstdio>
#include <set>
#include <string>

#include "notify_logic.h"

using namespace notify_logic;

static int failures = 0;
#define CHECK(cond)                                                     \
    do {                                                                \
        if (!(cond)) {                                                  \
            std::printf("FAIL %s:%d: %s\n", __FILE__, __LINE__, #cond); \
            ++failures;                                                 \
        }                                                               \
    } while (0)

static SessionState st(const char *status, bool unread = false,
                       long long unreadSince = 0) {
    return {status, unread, unreadSince};
}

int main() {
    // classify: completed paths.
    CHECK(classify(st("working"), st("idle")) == Kind::Completed);
    CHECK(classify(st("starting"), st("idle")) == Kind::Completed);
    CHECK(classify(st("working"), st("idle", true)) == Kind::Completed);
    CHECK(classify(st("idle"), st("idle", true)) == Kind::Completed);
    // Unread rising while still busy is not completion.
    CHECK(classify(st("working"), st("working", true)) == Kind::None);
    // Busy -> stopped (user/host stopped it) does not notify.
    CHECK(classify(st("working"), st("stopped")) == Kind::None);
    CHECK(classify(st("idle"), st("working")) == Kind::None);
    CHECK(classify(st("needsYou"), st("idle")) == Kind::None);
    CHECK(classify(st("idle", true), st("idle")) == Kind::None);

    // classify: needsYou / error entry, priority over completed.
    CHECK(classify(st("working"), st("needsYou")) == Kind::NeedsYou);
    CHECK(classify(st("idle"), st("needsYou", true)) == Kind::NeedsYou);
    CHECK(classify(st("working"), st("error")) == Kind::Error);
    CHECK(classify(st("needsYou"), st("error", true)) == Kind::Error);
    // Staying in the same alerting status does not re-fire, even if
    // unread toggles.
    CHECK(classify(st("needsYou"), st("needsYou", true)) == Kind::None);
    CHECK(classify(st("error"), st("error", true)) == Kind::None);
    CHECK(classify(st("idle"), st("idle")) == Kind::None);

    // Tracker: first sight is baseline, even in an alerting state.
    Tracker t;
    CHECK(t.observe("h1", "s1", st("needsYou", true)) == Kind::None);
    CHECK(t.observe("h1", "s2", st("error")) == Kind::None);
    CHECK(t.observe("h1", "s3", st("working")) == Kind::None);

    // Real transition fires once; duplicate reports (status event
    // then overview with the same state) are deduped.
    CHECK(t.observe("h1", "s3", st("idle", true)) == Kind::Completed);
    CHECK(t.observe("h1", "s3", st("idle", true)) == Kind::None);
    CHECK(t.observe("h1", "s3", st("idle", true)) == Kind::None);

    // A new busy cycle can complete again.
    CHECK(t.observe("h1", "s3", st("working")) == Kind::None);
    CHECK(t.observe("h1", "s3", st("needsYou")) == Kind::NeedsYou);
    CHECK(t.observe("h1", "s3", st("working")) == Kind::None);
    CHECK(t.observe("h1", "s3", st("error")) == Kind::Error);

    // Same session id on another host is independent.
    CHECK(t.observe("h2", "s3", st("working")) == Kind::None);
    CHECK(t.observe("h2", "s3", st("idle")) == Kind::Completed);

    // Suppressed (currently open) transitions update the baseline:
    // no late fire when the same state is observed unsuppressed.
    CHECK(t.observe("h1", "s4", st("working")) == Kind::None);
    CHECK(t.observe("h1", "s4", st("idle", true), true) == Kind::None);
    CHECK(t.observe("h1", "s4", st("idle", true)) == Kind::None);
    // ...but the next real transition still fires.
    CHECK(t.observe("h1", "s4", st("working")) == Kind::None);
    CHECK(t.observe("h1", "s4", st("needsYou")) == Kind::NeedsYou);

    // Vanished sessions are forgotten: reappearance baselines
    // instead of replaying, other hosts are untouched.
    t.retainOnly("h1", std::set<std::string>{"s1"});
    CHECK(t.observe("h1", "s3", st("idle", true)) == Kind::None);
    CHECK(t.observe("h2", "s3", st("working")) == Kind::None);
    CHECK(t.observe("h2", "s3", st("idle")) == Kind::Completed);

    // Cooldown starts only when settings allow delivery. Flapping
    // transitions still update state while delivery is disabled.
    Tracker c;
    CHECK(c.observe("h", "s", st("working")) == Kind::None);
    CHECK(c.observe("h", "s", st("idle", true)) == Kind::Completed);
    CHECK(c.allowNotification("h", "s", Kind::Completed, 6000));
    // Unhandled flap: busy must not clear the episode latch,
    // so no re-notify/re-flash even after the cooldown.
    for (long long t = 12000; t < 300000; t += 6000) {
        CHECK(c.observe("h", "s", st("working")) == Kind::None);
        notify_logic::Kind suppressed = Kind::None;
        CHECK(c.observe("h", "s", st("idle", true), false,
                        &suppressed) == Kind::None);
        CHECK(suppressed == Kind::Completed);
        CHECK(!c.allowNotification("h", "s", Kind::Completed, t + 3000));
    }
    CHECK(c.observe("h", "s", st("needsYou")) == Kind::NeedsYou);
    CHECK(c.allowNotification("h", "s", Kind::NeedsYou, 30000));
    // Still unhandled: busy -> idle stays latched.
    CHECK(c.observe("h", "s", st("working")) == Kind::None);
    CHECK(c.observe("h", "s", st("idle", true)) == Kind::None);
    // Handled (unread clears while idle), then a new busy
    // cycle completes and notifies again.
    CHECK(c.observe("h", "s", st("idle")) == Kind::None);
    CHECK(c.observe("h", "s", st("working")) == Kind::None);
    CHECK(c.observe("h", "s", st("idle", true)) == Kind::Completed);
    CHECK(c.allowNotification("h", "s", Kind::Completed, 400000));

    // Same session under two identities (local vs hub-self
    // node name "HP", boss 2026-12-29): one completion toast.
    // The lagging duplicate path replays working -> idle
    // minutes later; neither the shared cooldown nor the
    // episode latch may let it fire again. A busy report
    // from the delivering identity starts a new episode.
    Tracker dup;
    CHECK(dup.observe("local", "s", st("working")) == Kind::None);
    CHECK(dup.observe("HP", "s", st("working")) == Kind::None);
    CHECK(dup.observe("local", "s", st("idle", true)) ==
          Kind::Completed);
    CHECK(dup.allowNotification("local", "s", Kind::Completed, 1000));
    // Duplicate path catches up within the cooldown.
    CHECK(dup.observe("HP", "s", st("idle", true)) == Kind::None);
    CHECK(!dup.allowNotification("HP", "s", Kind::Completed, 2000));
    // Lagging flap after the cooldown: HP working must not
    // end the episode local delivered.
    CHECK(dup.observe("HP", "s", st("working")) == Kind::None);
    CHECK(dup.observe("HP", "s", st("idle", true)) == Kind::None);
    // Session vanishing from one overview keeps the cooldown.
    dup.retainOnly("local", std::set<std::string>{});
    CHECK(!dup.allowNotification("HP", "s", Kind::Completed, 60000));
    // Unhandled busy on the delivering identity also keeps
    // the latch (canonicalisation makes HP/local one host).
    CHECK(dup.observe("local", "s", st("working")) == Kind::None);
    CHECK(dup.observe("local", "s", st("idle", true)) == Kind::None);
    // Handled, then a genuine new cycle re-fires.
    CHECK(dup.observe("local", "s", st("idle")) == Kind::None);
    CHECK(dup.observe("local", "s", st("working")) == Kind::None);
    CHECK(dup.observe("local", "s", st("idle", true)) ==
          Kind::Completed);
    CHECK(dup.allowNotification("local", "s", Kind::Completed,
                                300000));

    Tracker disabled;
    CHECK(disabled.observe("h", "s", st("working")) == Kind::None);
    CHECK(disabled.observe("h", "s", st("needsYou")) == Kind::NeedsYou);
    // Category disabled: latch undelivered so enabling later
    // does not replay the stale episode on a flap.
    disabled.noteUndelivered("h", "s", Kind::NeedsYou);
    CHECK(disabled.observe("h", "s", st("working")) == Kind::None);
    CHECK(disabled.observe("h", "s", st("needsYou")) == Kind::None);
    // Handled + new cycle fires once enabled.
    CHECK(disabled.observe("h", "s", st("idle")) == Kind::None);
    CHECK(disabled.observe("h", "s", st("working")) == Kind::None);
    CHECK(disabled.observe("h", "s", st("needsYou")) == Kind::NeedsYou);
    CHECK(disabled.allowNotification("h", "s", Kind::NeedsYou, 1000));

    // Viewed completion, then new output while idle (unread
    // rise) is a new episode without a busy cycle.
    Tracker viewed;
    CHECK(viewed.observe("h", "s", st("working")) == Kind::None);
    CHECK(viewed.observe("h", "s", st("idle", true)) ==
          Kind::Completed);
    CHECK(viewed.allowNotification("h", "s", Kind::Completed, 1000));
    viewed.markHandled("s");
    CHECK(viewed.observe("h", "s", st("idle")) == Kind::None);
    CHECK(viewed.observe("h", "s", st("idle", true)) ==
          Kind::Completed);

    // Boss 2026-12-29: viewed the flashing session, minutes
    // later same toast+flash with no session update.
    // (a) Idle+unread=false overview churn must not arm
    // handled; a working/idle flap then stays latched.
    Tracker churn;
    CHECK(churn.observe("local", "s", st("working")) == Kind::None);
    CHECK(churn.observe("local", "s", st("idle")) ==
          Kind::Completed);
    CHECK(churn.allowNotification("local", "s", Kind::Completed,
                                  1000));
    for (int i = 0; i < 5; ++i)
        CHECK(churn.observe("local", "s", st("idle")) == Kind::None);
    CHECK(churn.observe("local", "s", st("working")) == Kind::None);
    CHECK(churn.observe("local", "s", st("idle", true)) ==
          Kind::None);
    CHECK(!churn.allowNotification("local", "s", Kind::Completed,
                                   400000));
    // (b) Same unread_since version never re-delivers, even
    // after viewing + unread/busy flap past the cooldown.
    Tracker ver;
    CHECK(ver.observe("local", "s", st("working")) == Kind::None);
    CHECK(ver.observe("local", "s", st("idle", true, 111)) ==
          Kind::Completed);
    CHECK(ver.allowNotification("local", "s", Kind::Completed,
                                1000, 111));
    ver.markHandled("s"); // taskbar click, viewed
    CHECK(ver.observe("local", "s", st("idle")) == Kind::None);
    CHECK(ver.observe("local", "s", st("idle", true, 111)) ==
          Kind::None);
    CHECK(ver.observe("local", "s", st("working")) == Kind::None);
    CHECK(ver.observe("local", "s", st("idle", true, 111)) ==
          Kind::None);
    CHECK(!ver.allowNotification("local", "s", Kind::Completed,
                                 400000, 111));
    // Genuine new completion: new unread_since version fires.
    CHECK(ver.observe("local", "s", st("idle")) == Kind::None);
    CHECK(ver.observe("local", "s", st("working")) == Kind::None);
    CHECK(ver.observe("local", "s", st("idle", true, 222)) ==
          Kind::Completed);
    CHECK(ver.allowNotification("local", "s", Kind::Completed,
                                500000, 222));
    // (c) Busy flap under the duplicate identity does not
    // clear a handled episode delivered as local.
    Tracker ident;
    CHECK(ident.observe("local", "s", st("working")) == Kind::None);
    CHECK(ident.observe("local", "s", st("idle", true)) ==
          Kind::Completed);
    CHECK(ident.allowNotification("local", "s", Kind::Completed,
                                  1000));
    ident.markHandled("s");
    CHECK(ident.observe("HP", "s", st("working")) == Kind::None);
    CHECK(ident.observe("HP", "s", st("idle", true)) == Kind::None);
    CHECK(!ident.allowNotification("HP", "s", Kind::Completed,
                                   400000));

    // Taskbar flash: all enabled notification types get native attention
    // when the window is not already in front of the user.
    CHECK(shouldFlashTaskbar(Kind::NeedsYou, true, true, false, false));
    CHECK(shouldFlashTaskbar(Kind::Error, true, true, true, true));
    CHECK(shouldFlashTaskbar(Kind::Completed, true, true, false, false));
    CHECK(shouldFlashTaskbar(Kind::NeedsYou, true, false, false, false));
    CHECK(!shouldFlashTaskbar(Kind::NeedsYou, true, true, true, false));
    CHECK(!shouldFlashTaskbar(Kind::NeedsYou, false, true, false, false));
    CHECK(!shouldFlashTaskbar(Kind::None, true, true, false, false));
    // Bounded flash count matching Windows ForegroundFlashCount
    // default; 0/TIMERNOFG would flash until foreground.
    CHECK(kTaskbarFlashCount == 7);

    if (failures == 0) std::printf("notify_logic_test: all checks passed\n");
    return failures == 0 ? 0 : 1;
}
