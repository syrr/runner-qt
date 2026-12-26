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

static SessionState st(const char *status, bool unread = false) {
    return {status, unread};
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

    // Cooldown: flapping working<->idle every ~6s (overview
    // ticks) re-fires Completed once per window, not per flap;
    // a different kind still fires inside the window.
    Tracker c;
    CHECK(c.observe("h", "s", st("working"), false, 0) == Kind::None);
    CHECK(c.observe("h", "s", st("idle", true), false, 6000) ==
          Kind::Completed);
    for (long long t = 12000; t < 120000; t += 6000) {
        CHECK(c.observe("h", "s", st("working"), false, t) ==
              Kind::None);
        CHECK(c.observe("h", "s", st("idle", true), false, t + 3000) ==
              Kind::None);
    }
    CHECK(c.observe("h", "s", st("needsYou"), false, 30000) ==
          Kind::NeedsYou);
    CHECK(c.observe("h", "s", st("working"), false, 126000) ==
          Kind::None);
    CHECK(c.observe("h", "s", st("idle", true), false, 132000) ==
          Kind::Completed);

    // Taskbar flash: needsYou/error only, setting-gated, and
    // only when the window is not already in front of the user.
    CHECK(shouldFlashTaskbar(Kind::NeedsYou, true, true, false, false));
    CHECK(shouldFlashTaskbar(Kind::Error, true, true, true, true));
    CHECK(shouldFlashTaskbar(Kind::NeedsYou, true, false, false, false));
    CHECK(!shouldFlashTaskbar(Kind::NeedsYou, true, true, true, false));
    CHECK(!shouldFlashTaskbar(Kind::Completed, true, true, false, false));
    CHECK(!shouldFlashTaskbar(Kind::NeedsYou, false, true, false, false));
    CHECK(!shouldFlashTaskbar(Kind::None, true, true, false, false));

    if (failures == 0) std::printf("notify_logic_test: all checks passed\n");
    return failures == 0 ? 0 : 1;
}
