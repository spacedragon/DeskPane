import AppKit
import DeskPaneCore

struct PairingRequestForm {
    let address: String
    let port: UInt16
    let fingerprint: String
    let pairingCode: String
}

final class PairingSheetController {
    static func present(on parentWindow: NSWindow, completion: @escaping (PairingRequestForm?) -> Void) {
        let alert = NSAlert()
        alert.messageText = "Pair Windows Host"
        alert.informativeText = "Enter the LAN or Tailscale address, Host SHA-256 certificate fingerprint, and one-time pairing code."
        alert.addButton(withTitle: "Pair")
        alert.addButton(withTitle: "Cancel")

        let stack = NSStackView()
        stack.orientation = .vertical
        stack.alignment = .leading
        stack.spacing = 8
        stack.frame = NSRect(x: 0, y: 0, width: 380, height: 140)

        let addrField = NSTextField(string: "127.0.0.1:39450")
        addrField.placeholderString = "Host IP or Tailscale hostname:port (e.g. 100.x.y.z:39450)"
        addrField.frame = NSRect(x: 0, y: 0, width: 380, height: 24)

        let fpField = NSTextField(string: "")
        fpField.placeholderString = "SHA-256 Fingerprint (64 hex chars or AA:BB:...)"
        fpField.frame = NSRect(x: 0, y: 0, width: 380, height: 24)

        let codeField = NSTextField(string: "")
        codeField.placeholderString = "6-digit one-time pairing code"
        codeField.frame = NSRect(x: 0, y: 0, width: 380, height: 24)

        stack.addArrangedSubview(NSTextField(labelWithString: "Host Address (LAN / Tailscale):"))
        stack.addArrangedSubview(addrField)
        stack.addArrangedSubview(NSTextField(labelWithString: "Server Certificate SHA-256 Fingerprint:"))
        stack.addArrangedSubview(fpField)
        stack.addArrangedSubview(NSTextField(labelWithString: "One-Time Pairing Code:"))
        stack.addArrangedSubview(codeField)

        alert.accessoryView = stack

        alert.beginSheetModal(for: parentWindow) { response in
            guard response == .alertFirstButtonReturn else {
                completion(nil)
                return
            }
            let rawAddr = addrField.stringValue.trimmingCharacters(in: .whitespacesAndNewlines)
            let parts = rawAddr.split(separator: ":", maxSplits: 1)
            let host = String(parts.first ?? "")
            let port = parts.count > 1 ? (UInt16(parts[1]) ?? 39450) : 39450
            let fp = TLSFingerprint.normalize(fpField.stringValue)
            let code = codeField.stringValue.trimmingCharacters(in: .whitespacesAndNewlines)

            guard !host.isEmpty, fp.count == 64, !code.isEmpty else {
                let err = NSAlert()
                err.messageText = "Invalid Pairing Details"
                err.informativeText = "Please enter a valid host address, 64-character SHA-256 fingerprint, and pairing code."
                err.runModal()
                completion(nil)
                return
            }

            completion(PairingRequestForm(address: host, port: port, fingerprint: fp, pairingCode: code))
        }
    }
}
