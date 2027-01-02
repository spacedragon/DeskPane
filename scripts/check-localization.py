"""Check the shipped UI catalog, including code for other platforms."""

from pathlib import Path
import re

ROOT = Path(__file__).resolve().parents[1]
CATALOG = ROOT / "host/crates/deskpane-i18n/src/messages.rs"
# Raw Unicode data used by the terminal emulator, clipboard, paste tests,
# and localized Windows Start Menu shortcut filtering.
FIXTURES = {
    "client-gpui/src/model/terminal.rs": {"你好", "你", "中文"},
    "client-gpui/src/ui/main_window/pairing/paste.rs": {"短号", "码"},
    "host/crates/deskpane-host/src/service_clipboard.rs": {"本地"},
    "host/crates/deskpane-host/src/remote_app/windows.rs": {
        "卸载",
        "反安装",
        "解除安装",
        "修复",
        "帮助",
        "自述",
        "卸载某某软件",
        "修复工具",
    },
}

# Names of components that mean nothing to the user. The command line and
# strings of earlier versions may contain them.
INTERNAL = re.compile("iroh", re.I)
CONSOLE = {
    "host/crates/deskpane-host/src/capabilities.rs",
    "host/crates/deskpane-host/src/cli.rs",
    "host/crates/deskpane-i18n/src/lib.rs",
}


def internal_prose(line):
    # A sentence that names a component, for example in an error. Identifiers,
    # file names and log messages do not reach the interface.
    if re.match(r"\s*//|\s*#", line) or re.search(r"\b(tracing::|eprintln!|println!)", line):
        return False
    strings = re.findall(r'"((?:[^"\\]|\\.)*)"', line)
    return any(INTERNAL.search(s) and " " in s for s in strings)


def check_sources():
    for directory in (
        "client-gpui/src",
        "client-gpui/swift-bridge/Sources",
        "client-macos/Sources/DeskPaneCore",
        "host/crates",
    ):
        for path in (ROOT / directory).rglob("*"):
            if path.suffix not in {".rs", ".swift"} or path == CATALOG:
                continue
            name = path.relative_to(ROOT).as_posix()
            if "/tests/" in name:
                continue
            text = path.read_text()
            shipped = path.suffix == ".rs" and name not in CONSOLE and path.name != "tests.rs"
            for n, line in enumerate(text.splitlines(), 1):
                if shipped and internal_prose(line):
                    raise SystemExit(f"{name}:{n}: do not name internal components in a message")
                han = set(re.findall(r"[\u3400-\u9fff]+", line))
                if han - FIXTURES.get(name, set()):
                    raise SystemExit(f"{name}:{n}: move Chinese text into the catalog")


def check_catalog():
    # Rust checks every format string and call site. Also compare format
    # specifiers, duplicate placeholders and empty translations here.
    text = CATALOG.read_text()
    entries = re.findall(r"^message!\((\w+)(.*?)\);$", text, re.M | re.S)
    if not entries or len(entries) != text.count("message!("):
        raise SystemExit("Cannot read all message declarations")
    for key, entry in entries:
        translations = re.findall(r'"((?:[^"\\]|\\.)*)"', entry)
        if len(translations) != 3 or not all(t.strip() for t in translations):
            raise SystemExit(f"{key}: expected three nonempty translations")
        if any(INTERNAL.search(t) for t in translations):
            raise SystemExit(f"{key}: do not name internal components in the interface")
        fields = [sorted(re.findall(r"\{[^}]+\}", t)) for t in translations]
        if fields[0] != fields[1] or fields[0] != fields[2]:
            raise SystemExit(f"{key}: inconsistent placeholders")
    for locale in ("en", "zh-Hans", "zh-Hant"):
        path = ROOT / f"assets/localizations/{locale}.lproj/InfoPlist.strings"
        for key in ("Camera", "Microphone", "LocalNetwork", "ScreenCapture"):
            if f'"NS{key}UsageDescription"' not in path.read_text():
                raise SystemExit(f"{locale}: missing {key} prompt")
    print(f"Checked {len(entries)} messages in all three languages")


if __name__ == "__main__":
    check_sources()
    check_catalog()
