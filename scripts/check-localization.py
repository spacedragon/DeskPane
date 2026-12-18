"""Check the shipped UI catalog, including code for other platforms."""

from pathlib import Path
import re

ROOT = Path(__file__).resolve().parents[1]
CATALOG = ROOT / "host/crates/deskpane-i18n/src/messages.rs"
# Raw Unicode data used by the terminal emulator and clipboard tests.
FIXTURES = {
    "client-gpui/src/model/terminal.rs": {"你好", "你", "中文"},
    "host/crates/deskpane-host/src/service_clipboard.rs": {"本地"},
}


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
            for n, line in enumerate(path.read_text().splitlines(), 1):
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
        fields = [sorted(re.findall(r"\{[^}]+\}", t)) for t in translations]
        if fields[0] != fields[1] or fields[0] != fields[2]:
            raise SystemExit(f"{key}: inconsistent placeholders")
    for locale in ("en", "zh-Hans", "zh-Hant"):
        path = ROOT / f"assets/localizations/{locale}.lproj/InfoPlist.strings"
        for key in ("Camera", "Microphone", "LocalNetwork"):
            if f'"NS{key}UsageDescription"' not in path.read_text():
                raise SystemExit(f"{locale}: missing {key} prompt")
    print(f"Checked {len(entries)} messages in all three languages")


if __name__ == "__main__":
    check_sources()
    check_catalog()
