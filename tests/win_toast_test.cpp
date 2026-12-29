// Toast XML: escaping, launch attribute, silent audio.
#include "win_toast.h"

#include <QCoreApplication>
#include <cstdio>

static int failures = 0;
#define CHECK(cond)                                                        \
    do {                                                                   \
        if (!(cond)) {                                                     \
            std::printf("FAIL %s:%d %s\n", __FILE__, __LINE__, #cond);     \
            ++failures;                                                    \
        }                                                                  \
    } while (0)

int main(int argc, char **argv) {
    QCoreApplication app(argc, argv);
    QString xml = win_toast::toastXml("任务完成：a<b>&\"c\"", "节点 · 点击打开会话",
                                      "host1\x1f" "sess1", true);
    // Launch payload is percent-encoded: a raw U+001F separator is
    // illegal in XML 1.0 and made LoadXml reject every toast.
    CHECK(xml.startsWith("<toast launch=\"host1%1Fsess1\">"));
    CHECK(!xml.contains(QChar(0x1f)));
    CHECK(xml.contains("<text>任务完成：a&lt;b&gt;&amp;&quot;c&quot;</text>"));
    CHECK(xml.contains("template=\"ToastGeneric\""));
    CHECK(!xml.contains("silent"));
    QString ctrl = win_toast::toastXml(
        QStringLiteral("a\x01\x1f" "b"), "x\ty", "", true);
    CHECK(ctrl.contains("<text>ab</text>"));
    CHECK(!ctrl.contains(QChar(0x01)));
    QString quiet = win_toast::toastXml("t", "b", "", false);
    CHECK(quiet.contains("<audio silent=\"true\"/>"));
    CHECK(QString::fromLatin1(win_toast::appUserModelId()) == "syrr.RunnerQt2");
    CHECK(!xml.contains("appLogoOverride"));
    // #2: add_Activated is vtable slot 11, not 6 (get_Content).
    CHECK(win_toast::kSlotAddActivated == 11);
    // IToastNotification2: put_Tag 6, put_Group 8.
    CHECK(win_toast::kSlotPutTag == 6);
    CHECK(win_toast::kSlotPutGroup == 8);
    // Replacement tag: single key verbatim, multi hashed and
    // order-independent, distinct sets distinct tags.
    CHECK(win_toast::toastTag({}).isEmpty());
    CHECK(win_toast::toastTag({"sess1.1"}) == "sess1.1");
    QString multi = win_toast::toastTag({"sess1.1", "sess2.2"});
    CHECK(multi.size() == 32);
    CHECK(multi == win_toast::toastTag({"sess2.2", "sess1.1"}));
    CHECK(multi != win_toast::toastTag({"sess1.1", "sess2.1"}));
    CHECK(multi != win_toast::toastTag({"sess1.1"}));
#ifndef Q_OS_WIN
    CHECK(!win_toast::ensureIdentity());
    CHECK(!win_toast::show("t", "b", "", true, nullptr));
#endif
    std::printf(failures ? "%d failures\n" : "all ok\n", failures);
    return failures ? 1 : 0;
}
