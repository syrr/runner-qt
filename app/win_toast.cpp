#include "win_toast.h"

#include <QCoreApplication>
#include <QCryptographicHash>
#include <QDir>
#include <QFileInfo>
#include <QFile>
#include <QStandardPaths>

namespace {
QString g_lastError;
void setError(const char *stage, long hr) {
    g_lastError = QStringLiteral("%1 0x%2")
                      .arg(QLatin1String(stage))
                      .arg(QString::number(quint32(hr), 16)
                               .rightJustified(8, QLatin1Char('0'))
                               .toUpper());
}
} // namespace

QString win_toast::lastError() { return g_lastError; }

QString win_toast::toastXml(const QString &title, const QString &body,
                            const QString &launch, bool sound) {
    // XML 1.0 forbids most C0 controls outright -- one raw
    // U+001F (our host/session separator) in the launch
    // attribute made LoadXml reject every toast, test and
    // real alike (boss device, v0.23.23). Strip illegal
    // controls from text, percent-encode the launch payload.
    auto esc = [](const QString &in) {
        QString s;
        s.reserve(in.size());
        for (QChar c : in) {
            ushort u = c.unicode();
            if (u < 0x20 && u != '\t' && u != '\n' && u != '\r')
                continue;
            s += c;
        }
        return s.replace('&', "&amp;").replace('<', "&lt;")
            .replace('>', "&gt;").replace('"', "&quot;");
    };
    QString encLaunch;
    for (unsigned char b : launch.toUtf8()) {
        bool unreserved = (b >= 'A' && b <= 'Z') ||
                          (b >= 'a' && b <= 'z') ||
                          (b >= '0' && b <= '9') || b == '-' ||
                          b == '_' || b == '.' || b == '~';
        if (unreserved)
            encLaunch += QChar(b);
        else
            encLaunch += QLatin1Char('%') +
                         QString::number(b, 16)
                             .rightJustified(2, QLatin1Char('0'))
                             .toUpper();
    }
    QString xml = "<toast launch=\"" + encLaunch +
                  "\"><visual><binding template=\"ToastGeneric\">";
    xml += "<text>" + esc(title) + "</text>"
           "<text>" + esc(body) + "</text>"
           "</binding></visual>";
    if (!sound) xml += "<audio silent=\"true\"/>";
    xml += "</toast>";
    return xml;
}

QString win_toast::toastTag(const QStringList &keys) {
    if (keys.isEmpty()) return QString();
    if (keys.size() == 1) return keys.first().left(64);
    QStringList sorted = keys;
    sorted.sort();
    return QString::fromLatin1(
        QCryptographicHash::hash(sorted.join(QChar(0x1f)).toUtf8(),
                                 QCryptographicHash::Sha256)
            .toHex()
            .left(32));
}

#ifndef Q_OS_WIN
bool win_toast::ensureIdentity(QString *) {
    setError("ensureIdentity(not-windows)", 0x80004001L);
    return false;
}
void win_toast::setProcessAumid() {}
bool win_toast::identityInstalled(QString *) { return false; }
bool win_toast::show(const QString &, const QString &, const QString &,
                     bool, std::function<void()>, const QString &) {
    setError("show(not-windows)", 0x80004001L);
    return false;
}
#else

#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#include <objbase.h>
#include <propkey.h>
#include <propsys.h>
#include <shlobj.h>
#include <shobjidl.h>

#include <atomic>
#include <memory>
#include <mutex>
#include <vector>

// combase / shell32 entry points not in the default import set we
// link; declared here, linked via CMake (runtimeobject.lib;
// there is no combase.lib in the SDK)

extern "C" {
HRESULT WINAPI WindowsCreateString(const WCHAR *, UINT32, void **);
HRESULT WINAPI WindowsDeleteString(void *);
HRESULT WINAPI RoActivateInstance(void *, void **);
HRESULT WINAPI RoGetActivationFactory(void *, const GUID &, void **);
HRESULT WINAPI RoInitialize(int);
void WINAPI RoUninitialize();
HRESULT WINAPI SetCurrentProcessExplicitAppUserModelID(const WCHAR *);
}

namespace {

// ---- tiny COM helpers -------------------------------------------------
struct ComPtr {
    void *p = nullptr;
    ~ComPtr() { reset(); }
    void reset() {
        if (p) {
            auto *vt = *reinterpret_cast<void ***>(p);
            reinterpret_cast<ULONG(WINAPI *)(void *)>(vt[2])(p);
            p = nullptr;
        }
    }
    void *get() const { return p; }
    void **put() { reset(); return &p; }
    explicit operator bool() const { return p != nullptr; }
};

void **vtable(void *obj) { return *reinterpret_cast<void ***>(obj); }

HRESULT queryInterface(void *obj, const GUID &iid, void **out) {
    using Fn = HRESULT(WINAPI *)(void *, const GUID &, void **);
    return reinterpret_cast<Fn>(vtable(obj)[0])(obj, iid, out);
}

struct HString {
    void *h = nullptr;
    explicit HString(const QString &s) {
        std::wstring w = s.toStdWString();
        WindowsCreateString(w.c_str(), UINT32(w.size()), &h);
    }
    ~HString() { if (h) WindowsDeleteString(h); }
};

// WinRT interface IIDs (stable ABI constants).
const GUID IID_IXmlDocumentIO = {0x6CD0E74E, 0xEE65, 0x4489,
    {0x9E, 0xBF, 0xCA, 0x43, 0xE8, 0x7B, 0xA6, 0x37}};
const GUID IID_IToastNotificationFactory = {0x04124B20, 0x82C6, 0x4229,
    {0xB1, 0x09, 0xFD, 0x9E, 0xD4, 0x66, 0x2B, 0x53}};
const GUID IID_IToastNotificationManagerStatics = {0x50AC103F, 0xD235, 0x4598,
    {0xBB, 0xEF, 0x98, 0xFE, 0x4D, 0x1A, 0x3A, 0xD4}};
const GUID IID_IToastNotification = {0x997E2675, 0x059E, 0x4E60,
    {0x8B, 0x06, 0x17, 0x60, 0x91, 0x7C, 0x8B, 0x80}};
const GUID IID_IToastNotification2 = {0x9DFB9FD1, 0x143A, 0x490E,
    {0x90, 0xBF, 0xB9, 0xFB, 0xA7, 0x13, 0x2D, 0xE7}};
// IInspectable occupies slots 0..5; interface methods follow in
// MIDL declaration order:
//   IXmlDocumentIO::LoadXml @6
//   IToastNotificationFactory::CreateToastNotification @6
//   IToastNotificationManagerStatics::CreateToastNotifier @6,
//     CreateToastNotifierWithId @7 (unpackaged must use this one)
//   IToastNotifier::Show @6
//   IToastNotification::add_Activated @11 (see win_toast.h)

// ActivatedHandler implements the delegate ABI, which derives from
// IUnknown: QueryInterface, AddRef, Release, then Invoke at slot 3.
// Only the parameterized handler IID and IUnknown are accepted by
// QueryInterface, so the runtime never calls past the 4-slot table.
// The callback runs on a WinRT thread; the caller marshals to the GUI
// thread.
struct ActivatedHandler {
    void **vt;
    std::atomic<long> refs{1};
    std::function<void()> cb;
    // Only the parameterized Activated handler IID (from the SDK's
    // windows.ui.notifications.h) and IUnknown reach our 4-slot table;
    // any other IID must fail so the runtime never reads past it.
    static HRESULT WINAPI qi(void *self, const GUID &iid, void **out) {
        static const GUID iidActivated = {
            0xab54de2d, 0x97d9, 0x5528,
            {0xb6, 0xad, 0x10, 0x5a, 0xfe, 0x15, 0x65, 0x30}};
        static const GUID iidIUnknown = {
            0x00000000, 0x0000, 0x0000,
            {0xc0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46}};
        if (!out) return E_POINTER;
        if (iid != iidActivated && iid != iidIUnknown) {
            *out = nullptr;
            return E_NOINTERFACE;
        }
        *out = self;
        reinterpret_cast<ActivatedHandler *>(self)->refs++;
        return S_OK;
    }
    static ULONG WINAPI addRef(void *self) {
        return ULONG(++reinterpret_cast<ActivatedHandler *>(self)->refs);
    }
    static ULONG WINAPI release(void *self) {
        auto *h = reinterpret_cast<ActivatedHandler *>(self);
        long n = --h->refs;
        if (n == 0) delete h;
        return ULONG(n);
    }
    static HRESULT WINAPI invoke(void *self, void *, void *) {
        auto *h = reinterpret_cast<ActivatedHandler *>(self);
        if (h->cb) h->cb();
        return S_OK;
    }
    static void **vtablePtr() {
        static void *table[] = {reinterpret_cast<void *>(&qi),
                                reinterpret_cast<void *>(&addRef),
                                reinterpret_cast<void *>(&release),
                                reinterpret_cast<void *>(&invoke)};
        return table;
    }
};

// Toasts whose Activated handler must stay alive until clicked or
// dismissed. Kept (bounded) for the process lifetime; each entry
// holds the notification + handler refs.
struct LiveToast {
    ComPtr notification;
    ActivatedHandler *handler = nullptr; // one ref held here
    ~LiveToast() {
        if (handler) ActivatedHandler::release(handler);
    }
};
std::mutex g_liveMutex;
std::vector<std::unique_ptr<LiveToast>> g_live;

QString shortcutPath() {
    QString programs = QStandardPaths::writableLocation(
        QStandardPaths::ApplicationsLocation);
    if (programs.isEmpty()) return QString();
    return QDir(programs).filePath("RunnerQt.lnk");
}

// True when the existing shortcut targets this exe AND carries
// our AUMID. Existence alone proved nothing: a shortcut without
// System.AppUserModel.ID (user-made, or property lost) made
// ensureIdentity skip the rewrite while WinRT rejected the
// notifier -- identity looked installed, toasts never showed.
// Versioned icon file extracted from resources: the toast
// header icon is cached per AUMID + icon path, and the exe
// path never changes across rebrands, so pointing the
// shortcut at a fresh-named .ico forces a re-read.
QString brandIconPath() {
    QString dir = QStandardPaths::writableLocation(
        QStandardPaths::AppDataLocation);
    if (dir.isEmpty()) return QString();
    QString path = QDir(dir).filePath("runnerqt-amber-v2.ico");
    QFile src(":/icons/app-icon.ico");
    if (!src.open(QIODevice::ReadOnly)) return QString();
    QByteArray bytes = src.readAll();
    if (QFileInfo(path).size() != bytes.size()) {
        QDir().mkpath(dir);
        QFile dst(path);
        if (!dst.open(QIODevice::WriteOnly) ||
            dst.write(bytes) != bytes.size())
            return QString();
    }
    return path;
}

bool shortcutIdentityOk(const QString &path, const QString &exe) {
    if (path.isEmpty() || !QFileInfo::exists(path)) return false;
    ComPtr link;
    if (FAILED(CoCreateInstance(CLSID_ShellLink, nullptr,
                                CLSCTX_INPROC_SERVER, IID_IShellLinkW,
                                link.put())))
        return false;
    ComPtr persist;
    if (FAILED(queryInterface(link.get(), IID_IPersistFile,
                              persist.put())))
        return false;
    if (FAILED(static_cast<IPersistFile *>(persist.get())
                   ->Load(path.toStdWString().c_str(), STGM_READ)))
        return false;
    WCHAR target[MAX_PATH] = {};
    if (FAILED(static_cast<IShellLinkW *>(link.get())
                   ->GetPath(target, MAX_PATH, nullptr, 0)) ||
        QString::fromWCharArray(target).compare(
            QDir::toNativeSeparators(exe), Qt::CaseInsensitive) != 0)
        return false;
    // Icon location must be the versioned brand .ico: a
    // shortcut pointing at the exe keeps serving the cached
    // pre-rebrand tile in the toast header.
    const QString brandIcon = brandIconPath();
    WCHAR iconPath[MAX_PATH] = {};
    int iconIndex = -1;
    if (brandIcon.isEmpty() ||
        FAILED(static_cast<IShellLinkW *>(link.get())
                   ->GetIconLocation(iconPath, MAX_PATH,
                                     &iconIndex)) ||
        iconIndex != 0 ||
        QString::fromWCharArray(iconPath).compare(
            QDir::toNativeSeparators(brandIcon),
            Qt::CaseInsensitive) != 0)
        return false;
    ComPtr store;
    if (FAILED(queryInterface(link.get(), IID_IPropertyStore,
                              store.put())))
        return false;
    PROPVARIANT pv;
    PropVariantInit(&pv);
    HRESULT hr = static_cast<IPropertyStore *>(store.get())
                     ->GetValue(PKEY_AppUserModel_ID, &pv);
    bool ok = SUCCEEDED(hr) && pv.vt == VT_LPWSTR && pv.pwszVal &&
              QString::fromWCharArray(pv.pwszVal) ==
                  QLatin1String(win_toast::appUserModelId());
    PropVariantClear(&pv);
    return ok;
}

} // namespace

bool win_toast::identityInstalled(QString *pathOut) {
    QString path = shortcutPath();
    if (pathOut) *pathOut = path;
    return shortcutIdentityOk(
        path, QCoreApplication::applicationFilePath());
}

void win_toast::setProcessAumid() {
    std::wstring aumid = QString::fromLatin1(appUserModelId()).toStdWString();
    SetCurrentProcessExplicitAppUserModelID(aumid.c_str());
}

bool win_toast::ensureIdentity(QString *pathOut) {
    const QString path = shortcutPath();
    if (pathOut) *pathOut = path;
    std::wstring aumid = QString::fromLatin1(appUserModelId()).toStdWString();
    HRESULT hr = SetCurrentProcessExplicitAppUserModelID(aumid.c_str());
    if (FAILED(hr)) {
        setError("SetCurrentProcessExplicitAppUserModelID", hr);
        return false;
    }
    if (path.isEmpty()) {
        setError("shortcutPath(empty)", 0x80070057L);
        return false;
    }
    const QString exe = QCoreApplication::applicationFilePath();
    // Skip the rewrite only when target AND AUMID both check
    // out (see shortcutIdentityOk).
    if (shortcutIdentityOk(path, exe)) return true;

    QDir().mkpath(QFileInfo(path).absolutePath());
    ComPtr link;
    hr = CoCreateInstance(CLSID_ShellLink, nullptr, CLSCTX_INPROC_SERVER,
                          IID_IShellLinkW, link.put());
    if (FAILED(hr)) { setError("CoCreateInstance(ShellLink)", hr); return false; }
    auto *sl = static_cast<IShellLinkW *>(link.get());
    sl->SetPath(QDir::toNativeSeparators(exe).toStdWString().c_str());
    sl->SetWorkingDirectory(
        QDir::toNativeSeparators(QFileInfo(exe).absolutePath())
            .toStdWString().c_str());
    sl->SetDescription(L"RunnerQt");
    const QString brandIcon = brandIconPath();
    sl->SetIconLocation(
        QDir::toNativeSeparators(brandIcon.isEmpty() ? exe : brandIcon)
            .toStdWString().c_str(), 0);

    ComPtr store;
    hr = queryInterface(link.get(), IID_IPropertyStore, store.put());
    if (FAILED(hr)) { setError("QI(IPropertyStore)", hr); return false; }
    PROPVARIANT pv;
    PropVariantInit(&pv);
    pv.vt = VT_LPWSTR;
    pv.pwszVal = const_cast<WCHAR *>(aumid.c_str());
    hr = static_cast<IPropertyStore *>(store.get())
             ->SetValue(PKEY_AppUserModel_ID, pv);
    // pv borrows aumid's buffer; do not PropVariantClear it.
    if (FAILED(hr)) { setError("SetValue(AppUserModel.ID)", hr); return false; }
    hr = static_cast<IPropertyStore *>(store.get())->Commit();
    if (FAILED(hr)) { setError("PropertyStore.Commit", hr); return false; }

    ComPtr persist;
    hr = queryInterface(link.get(), IID_IPersistFile, persist.put());
    if (FAILED(hr)) { setError("QI(IPersistFile)", hr); return false; }
    hr = static_cast<IPersistFile *>(persist.get())
             ->Save(path.toStdWString().c_str(), TRUE);
    if (FAILED(hr)) { setError("Shortcut.Save", hr); return false; }
    // Verify what landed on disk; a save that drops the AUMID
    // property must not report success.
    if (!shortcutIdentityOk(path, exe)) {
        setError("shortcutVerify(AUMID missing after save)", 0x80070490L);
        return false;
    }
    // Tell Explorer the shortcut changed so its icon cache
    // re-reads instead of serving the pre-rebrand tile.
    SHChangeNotify(SHCNE_UPDATEITEM, SHCNF_PATHW,
                   path.toStdWString().c_str(), nullptr);
    return true;
}

bool win_toast::show(const QString &title, const QString &body,
                     const QString &launch, bool sound,
                     std::function<void()> onActivated,
                     const QString &tag) {
    // GUI thread is STA (Qt/OleInitialize); S_FALSE = already
    // initialized in this apartment, which is fine.
    HRESULT initHr = RoInitialize(0 /* RO_INIT_SINGLETHREADED */);
    if (FAILED(initHr) && initHr != RPC_E_CHANGED_MODE) {
        setError("RoInitialize", initHr);
        return false;
    }
    const bool ownApartment = initHr == S_OK;
    auto finish = [ownApartment](bool ok) {
        if (ownApartment) RoUninitialize();
        return ok;
    };

    // XmlDocument + LoadXml
    ComPtr xmlDoc;
    {
        HString cls("Windows.Data.Xml.Dom.XmlDocument");
        HRESULT hr = cls.h ? RoActivateInstance(cls.h, xmlDoc.put())
                           : E_OUTOFMEMORY;
        if (FAILED(hr)) { setError("RoActivateInstance(XmlDocument)", hr); return finish(false); }
    }
    ComPtr xmlIO;
    {
        HRESULT hr = queryInterface(xmlDoc.get(), IID_IXmlDocumentIO,
                                    xmlIO.put());
        if (FAILED(hr)) { setError("QI(IXmlDocumentIO)", hr); return finish(false); }
    }
    {
        HString xml(toastXml(title, body, launch, sound));
        using Fn = HRESULT(WINAPI *)(void *, void *);
        HRESULT hr = xml.h ? reinterpret_cast<Fn>(vtable(xmlIO.get())[6])(
                                 xmlIO.get(), xml.h)
                           : E_OUTOFMEMORY;
        if (FAILED(hr)) { setError("LoadXml", hr); return finish(false); }
    }

    // ToastNotification via its factory (takes the XmlDocument)
    ComPtr toastFactory, toast;
    {
        HString cls("Windows.UI.Notifications.ToastNotification");
        HRESULT hr = cls.h ? RoGetActivationFactory(
                                 cls.h, IID_IToastNotificationFactory,
                                 toastFactory.put())
                           : E_OUTOFMEMORY;
        if (FAILED(hr)) { setError("RoGetActivationFactory(ToastNotification)", hr); return finish(false); }
    }
    {
        using Fn = HRESULT(WINAPI *)(void *, void *, void **);
        HRESULT hr = reinterpret_cast<Fn>(vtable(toastFactory.get())[6])(
            toastFactory.get(), xmlDoc.get(), toast.put());
        if (FAILED(hr)) { setError("CreateToastNotification", hr); return finish(false); }
    }

    // Click activation (in-process). Best effort: a toast without
    // the handler still shows and lands in Action Center.
    auto live = std::make_unique<LiveToast>();
    if (onActivated) {
        ComPtr toastIface;
        if (SUCCEEDED(queryInterface(toast.get(), IID_IToastNotification,
                                     toastIface.put()))) {
            auto *handler = new ActivatedHandler();
            handler->vt = ActivatedHandler::vtablePtr();
            handler->cb = std::move(onActivated);
            struct Token { int64_t value; } token{};
            using Fn = HRESULT(WINAPI *)(void *, void *, Token *);
            HRESULT hr = reinterpret_cast<Fn>(
                vtable(toastIface.get())[kSlotAddActivated])(
                toastIface.get(), handler, &token);
            if (SUCCEEDED(hr)) {
                live->handler = handler; // our initial ref
            } else {
                ActivatedHandler::release(handler);
            }
        }
    }

    // Replacement identity: same tag+group replaces the
    // previous toast in Action Center instead of stacking.
    // Best effort -- a toast without it still shows.
    if (!tag.isEmpty()) {
        ComPtr toast2;
        if (SUCCEEDED(queryInterface(toast.get(),
                                     IID_IToastNotification2,
                                     toast2.put()))) {
            using Fn = HRESULT(WINAPI *)(void *, void *);
            HString tagStr(tag.left(64));
            if (tagStr.h)
                reinterpret_cast<Fn>(vtable(toast2.get())[kSlotPutTag])(
                    toast2.get(), tagStr.h);
            HString groupStr(QStringLiteral("runnerqt"));
            if (groupStr.h)
                reinterpret_cast<Fn>(
                    vtable(toast2.get())[kSlotPutGroup])(toast2.get(),
                                                         groupStr.h);
        }
    }

    // Notifier for our AUMID + Show
    ComPtr mgrFactory, notifier;
    {
        HString cls("Windows.UI.Notifications.ToastNotificationManager");
        HRESULT hr = cls.h ? RoGetActivationFactory(
                                 cls.h,
                                 IID_IToastNotificationManagerStatics,
                                 mgrFactory.put())
                           : E_OUTOFMEMORY;
        if (FAILED(hr)) { setError("RoGetActivationFactory(ToastNotificationManager)", hr); return finish(false); }
    }
    {
        HString aumid(QString::fromLatin1(appUserModelId()));
        using Fn = HRESULT(WINAPI *)(void *, void *, void **);
        // Slot 7 = CreateToastNotifierWithId (slot 6 is the
        // parameterless packaged-only overload).
        HRESULT hr = aumid.h
            ? reinterpret_cast<Fn>(vtable(mgrFactory.get())[7])(
                  mgrFactory.get(), aumid.h, notifier.put())
            : E_OUTOFMEMORY;
        if (FAILED(hr)) { setError("CreateToastNotifierWithId", hr); return finish(false); }
    }
    {
        using Fn = HRESULT(WINAPI *)(void *, void *);
        HRESULT hr = reinterpret_cast<Fn>(vtable(notifier.get())[6])(
            notifier.get(), toast.get());
        if (FAILED(hr)) { setError("ToastNotifier.Show", hr); return finish(false); }
    }

    // Keep notification + handler alive for a later click.
    live->notification.p = toast.p;
    toast.p = nullptr;
    {
        std::lock_guard<std::mutex> lock(g_liveMutex);
        g_live.push_back(std::move(live));
        if (g_live.size() > 32)
            g_live.erase(g_live.begin(),
                         g_live.begin() + (g_live.size() - 32));
    }
    g_lastError.clear();
    return finish(true);
}
#endif // Q_OS_WIN
