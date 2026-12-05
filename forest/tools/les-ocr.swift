import Foundation
import Vision
import AppKit

// Batch Apple Vision OCR helper for LES v2 (runs on Apple Silicon Neural Engine).
// Reads one image file path per line from stdin, writes JSON {"path":"...","text":"..."} per line to stdout.

func recognizeText(at path: String) -> String {
    let url = URL(fileURLWithPath: path)
    guard let image = NSImage(contentsOf: url),
          let cgImage = image.cgImage(forProposedRect: nil, context: nil, hints: nil) else {
        return ""
    }

    let request = VNRecognizeTextRequest()
    request.recognitionLevel = .accurate
    request.recognitionLanguages = ["ru-RU", "en-US"]
    request.usesLanguageCorrection = true

    let handler = VNImageRequestHandler(cgImage: cgImage, options: [:])
    do {
        try handler.perform([request])
    } catch {
        return ""
    }

    guard let observations = request.results else {
        return ""
    }
    var lines: [String] = []
    lines.reserveCapacity(observations.count)
    for obs in observations {
        if let top = obs.topCandidates(1).first {
            let s = top.string.trimmingCharacters(in: .whitespacesAndNewlines)
            if !s.isEmpty {
                lines.append(s)
            }
        }
    }
    return lines.joined(separator: "\n")
}

struct OcrOutput: Encodable {
    let path: String
    let text: String
}

let encoder = JSONEncoder()
while let line = readLine() {
    let trimmed = line.trimmingCharacters(in: .whitespacesAndNewlines)
    if trimmed.isEmpty { continue }
    let text = recognizeText(at: trimmed)
    let out = OcrOutput(path: trimmed, text: text)
    if let data = try? encoder.encode(out), let json = String(data: data, encoding: .utf8) {
        print(json)
        fflush(stdout)
    }
}
