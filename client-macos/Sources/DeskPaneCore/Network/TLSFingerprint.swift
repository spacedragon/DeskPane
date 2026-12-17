import CryptoKit
import Foundation
import Security

public enum TLSFingerprint {
    /// Normalizes a SHA-256 hex fingerprint by removing colons, spaces, and `sha256:` prefix.
    public static func normalize(_ input: String) -> String {
        var s = input.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        if s.hasPrefix("sha256:") {
            s.removeFirst("sha256:".count)
        }
        return s.filter { $0.isHexDigit }
    }

    /// Formats a 64-char hex string as `AA:BB:CC:...` for human display.
    public static func format(_ rawHex: String) -> String {
        let clean = normalize(rawHex).uppercased()
        var parts: [String] = []
        var idx = clean.startIndex
        while idx < clean.endIndex {
            let next = clean.index(idx, offsetBy: 2, limitedBy: clean.endIndex) ?? clean.endIndex
            parts.append(String(clean[idx..<next]))
            idx = next
        }
        return parts.joined(separator: ":")
    }

    public static func sha256Hex(of derData: Data) -> String {
        let digest = SHA256.hash(data: derData)
        return digest.map { String(format: "%02x", $0) }.joined()
    }

    public static func extractLeafFingerprint(from trust: SecTrust) -> String? {
        guard let chain = SecTrustCopyCertificateChain(trust) as? [SecCertificate],
              let leaf = chain.first else {
            return nil
        }
        let der = SecCertificateCopyData(leaf) as Data
        return sha256Hex(of: der)
    }

    public static func constantTimeEquals(_ a: String, _ b: String) -> Bool {
        let lhs = Array(normalize(a).utf8)
        let rhs = Array(normalize(b).utf8)
        guard lhs.count == rhs.count && !lhs.isEmpty else { return false }
        var diff: UInt8 = 0
        for i in 0..<lhs.count {
            diff |= lhs[i] ^ rhs[i]
        }
        return diff == 0
    }
}
