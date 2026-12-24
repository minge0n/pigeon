// Renders the macOS app icon from the in-app PigeonMark.
//
// Usage: swift scripts/generate-macos-icon.swift [--svg out.svg] [--preview out.png]
// Writes bundle/AppIcon.icns. The mark geometry is read from crates/noon/src/icons.rs.
import AppKit
import Foundation

let repoRoot = URL(fileURLWithPath: #filePath).deletingLastPathComponent().deletingLastPathComponent()
let canvas: CGFloat = 1024
let cornerRatio: CGFloat = 0.225
let markWidthRatio: CGFloat = 0.58

func fail(_ message: String) -> Never {
    FileHandle.standardError.write(Data("generate-macos-icon: \(message)\n".utf8))
    exit(1)
}

func firstMatch(_ pattern: String, in text: String) -> String? {
    guard let regex = try? NSRegularExpression(pattern: pattern, options: [.dotMatchesLineSeparators]),
        let match = regex.firstMatch(in: text, range: NSRange(text.startIndex..., in: text)),
        let range = Range(match.range(at: 1), in: text)
    else { return nil }
    return String(text[range])
}

struct Mark {
    let pathData: String
    let strokeWidth: CGFloat

    static func load() -> Mark {
        let source = repoRoot.appendingPathComponent("crates/noon/src/icons.rs")
        guard let rust = try? String(contentsOf: source, encoding: .utf8),
            let svg = firstMatch("impl PigeonMark \\{.*?br##\"(.*?)\"##", in: rust),
            let data = firstMatch("<path d=\"([^\"]+)\"", in: svg),
            let width = firstMatch("stroke-width=\"([0-9.]+)\"", in: svg).flatMap(Double.init)
        else { fail("could not read PigeonMark from \(source.path)") }
        return Mark(pathData: data, strokeWidth: width)
    }

    /// Supports the commands Noon icons use: M, L, H, V, C and Z in both cases.
    func path() -> CGPath {
        let path = CGMutablePath()
        let tokens = try! NSRegularExpression(pattern: "[A-Za-z]|-?[0-9]*\\.?[0-9]+")
            .matches(in: pathData, range: NSRange(pathData.startIndex..., in: pathData))
            .map { String(pathData[Range($0.range, in: pathData)!]) }
        var index = 0
        var command: Character = "M"
        func number() -> CGFloat {
            guard index < tokens.count, let value = Double(tokens[index]) else {
                fail("malformed path data near token \(index)")
            }
            index += 1
            return value
        }
        while index < tokens.count {
            if let letter = tokens[index].first, letter.isLetter {
                command = letter
                index += 1
            }
            let isRelative = command.isLowercase
            let origin = path.isEmpty || !isRelative ? .zero : path.currentPoint
            func point() -> CGPoint {
                let x = number()
                return CGPoint(x: origin.x + x, y: origin.y + number())
            }
            switch command.uppercased() {
            case "M":
                path.move(to: point())
                command = isRelative ? "l" : "L"
            case "L": path.addLine(to: point())
            case "H": path.addLine(to: CGPoint(x: origin.x + number(), y: path.currentPoint.y))
            case "V": path.addLine(to: CGPoint(x: path.currentPoint.x, y: origin.y + number()))
            case "C":
                let (first, second) = (point(), point())
                path.addCurve(to: point(), control1: first, control2: second)
            case "Z": path.closeSubpath()
            default: fail("unsupported path command \(command)")
            }
        }
        return path
    }

    /// Centers the painted bounds, stroke included, in `rect`. The y axis points down.
    func placement(in rect: CGRect) -> (scale: CGFloat, x: CGFloat, y: CGFloat) {
        let bounds = path().boundingBoxOfPath.insetBy(dx: -strokeWidth / 2, dy: -strokeWidth / 2)
        let scale = rect.width * markWidthRatio / bounds.width
        return (scale, rect.midX - bounds.midX * scale, rect.midY - bounds.midY * scale)
    }
}

/// Continuous-curvature rounded rectangle: a circular arc eased into each edge, with matching
/// tangents where the segments meet. A smoothing of 0.6 is the macOS icon silhouette.
func continuousCorners(_ rect: CGRect) -> CGPath {
    let radius = rect.width * cornerRatio
    let smoothing: CGFloat = 0.6
    let reach = (1 + smoothing) * radius
    let easeAngle = smoothing * .pi / 4
    let arcSpan = sin((1 - smoothing) * .pi / 4) * radius * 2.squareRoot()
    let handle = radius * tan(easeAngle / 2)
    let c = handle * cos(easeAngle)
    let d = handle * sin(easeAngle)
    let b = (reach - arcSpan - c - d) / 3
    let a = 2 * b

    let path = CGMutablePath()
    path.move(to: CGPoint(x: reach, y: 0))
    for quarter in 0..<4 {
        let turn = CGAffineTransform(translationX: rect.width / 2, y: rect.width / 2)
            .rotated(by: CGFloat(quarter) * .pi / 2)
            .translatedBy(x: rect.width / 2, y: -rect.width / 2)
        path.addLine(to: CGPoint(x: -reach, y: 0), transform: turn)
        path.addCurve(
            to: CGPoint(x: -reach + a + b + c, y: d),
            control1: CGPoint(x: -reach + a, y: 0),
            control2: CGPoint(x: -reach + a + b, y: 0), transform: turn)
        path.addArc(
            center: CGPoint(x: -radius, y: radius), radius: radius,
            startAngle: -.pi / 2 + easeAngle, endAngle: -easeAngle, clockwise: false,
            transform: turn)
        path.addCurve(
            to: CGPoint(x: 0, y: reach),
            control1: CGPoint(x: 0, y: reach - a - b),
            control2: CGPoint(x: 0, y: reach - a), transform: turn)
    }
    path.closeSubpath()
    var origin = CGAffineTransform(translationX: rect.minX, y: rect.minY)
    return path.copy(using: &origin) ?? path
}

func svgNumber(_ value: CGFloat) -> String {
    let text = String(format: "%.2f", value)
    let trimmed = text.replacingOccurrences(of: "\\.?0+$", with: "", options: .regularExpression)
    return trimmed == "-0" ? "0" : trimmed
}

func svgPathData(_ path: CGPath) -> String {
    var data = ""
    path.applyWithBlock { pointer in
        let element = pointer.pointee
        func points(_ count: Int) -> String {
            (0..<count).map { "\(svgNumber(element.points[$0].x)) \(svgNumber(element.points[$0].y))" }
                .joined(separator: " ")
        }
        switch element.type {
        case .moveToPoint: data += "M\(points(1))"
        case .addLineToPoint: data += "L\(points(1))"
        case .addCurveToPoint: data += "C\(points(3))"
        case .addQuadCurveToPoint: data += "Q\(points(2))"
        case .closeSubpath: data += "Z"
        @unknown default: break
        }
    }
    return data
}

func tileSVG(_ mark: Mark) -> String {
    let tile = CGRect(x: 0, y: 0, width: canvas, height: canvas)
    let (scale, x, y) = mark.placement(in: tile)
    return """
        <svg xmlns="http://www.w3.org/2000/svg" width="1024" height="1024" viewBox="0 0 1024 1024" role="img" aria-label="Pigeon">
          <title>Pigeon</title>
          <path fill="#000000" d="\(svgPathData(continuousCorners(tile)))"/>
          <path fill="none" stroke="#ffffff" stroke-width="\(svgNumber(mark.strokeWidth))" stroke-linecap="round" stroke-linejoin="round" transform="translate(\(svgNumber(x)) \(svgNumber(y))) scale(\(String(format: "%.4f", scale)))" d="\(mark.pathData)"/>
        </svg>

        """
}

/// The macOS icon grid: an 824 pt body on a 1024 pt canvas, with the shadow in the margin.
func renderIcon(_ mark: Mark, pixels: Int) -> Data {
    guard
        let bitmap = NSBitmapImageRep(
            bitmapDataPlanes: nil, pixelsWide: pixels, pixelsHigh: pixels, bitsPerSample: 8,
            samplesPerPixel: 4, hasAlpha: true, isPlanar: false, colorSpaceName: .deviceRGB,
            bytesPerRow: 0, bitsPerPixel: 0),
        let context = NSGraphicsContext(bitmapImageRep: bitmap)?.cgContext
    else { fail("could not create a \(pixels) px bitmap") }

    let unit = CGFloat(pixels) / canvas
    context.setShouldAntialias(true)
    context.interpolationQuality = .high
    context.scaleBy(x: unit, y: unit)
    context.translateBy(x: 0, y: canvas)
    context.scaleBy(x: 1, y: -1)

    let body = CGRect(x: 100, y: 100, width: 824, height: 824)
    let shape = continuousCorners(body)
    context.saveGState()
    context.setShadow(
        offset: CGSize(width: 0, height: -12 * unit), blur: 28 * unit,
        color: CGColor(gray: 0, alpha: 0.28))
    context.addPath(shape)
    context.setFillColor(CGColor(gray: 0, alpha: 1))
    context.fillPath()
    context.restoreGState()

    context.saveGState()
    context.addPath(shape)
    context.clip()
    context.addPath(shape)
    context.setLineWidth(3)
    context.replacePathWithStrokedPath()
    context.clip()
    let rim = CGGradient(
        colorsSpace: CGColorSpaceCreateDeviceGray(),
        colors: [CGColor(gray: 1, alpha: 0.14), CGColor(gray: 1, alpha: 0.04)] as CFArray,
        locations: [0, 1])!
    context.drawLinearGradient(
        rim, start: CGPoint(x: 0, y: body.minY), end: CGPoint(x: 0, y: body.maxY), options: [])
    context.restoreGState()

    let (scale, x, y) = mark.placement(in: body)
    context.translateBy(x: x, y: y)
    context.scaleBy(x: scale, y: scale)
    context.addPath(mark.path())
    context.setStrokeColor(CGColor(gray: 1, alpha: 1))
    context.setLineWidth(mark.strokeWidth)
    context.setLineCap(.round)
    context.setLineJoin(.round)
    context.strokePath()

    guard let png = bitmap.representation(using: .png, properties: [:]) else {
        fail("could not encode the \(pixels) px icon")
    }
    return png
}

func write(_ data: Data, to url: URL) {
    do {
        try data.write(to: url)
    } catch {
        fail("could not write \(url.path): \(error.localizedDescription)")
    }
}

var arguments = Array(CommandLine.arguments.dropFirst())
func option(_ name: String) -> URL? {
    guard let index = arguments.firstIndex(of: name) else { return nil }
    guard index + 1 < arguments.count else { fail("\(name) needs a path") }
    let url = URL(fileURLWithPath: arguments[index + 1])
    arguments.removeSubrange(index...index + 1)
    return url
}

let mark = Mark.load()
let svgOutput = option("--svg")
let previewOutput = option("--preview")
if !arguments.isEmpty { fail("unknown arguments: \(arguments.joined(separator: " "))") }

if let svgOutput { write(Data(tileSVG(mark).utf8), to: svgOutput) }
if let previewOutput { write(renderIcon(mark, pixels: 1024), to: previewOutput) }

let iconset = FileManager.default.temporaryDirectory
    .appendingPathComponent("AppIcon-\(UUID().uuidString).iconset")
defer { try? FileManager.default.removeItem(at: iconset) }
do {
    try FileManager.default.createDirectory(at: iconset, withIntermediateDirectories: true)
} catch {
    fail("could not create \(iconset.path): \(error.localizedDescription)")
}
for points in [16, 32, 128, 256, 512] {
    write(
        renderIcon(mark, pixels: points),
        to: iconset.appendingPathComponent("icon_\(points)x\(points).png"))
    write(
        renderIcon(mark, pixels: points * 2),
        to: iconset.appendingPathComponent("icon_\(points)x\(points)@2x.png"))
}

let output = repoRoot.appendingPathComponent("bundle/AppIcon.icns")
let iconutil = Process()
iconutil.executableURL = URL(fileURLWithPath: "/usr/bin/iconutil")
iconutil.arguments = ["-c", "icns", iconset.path, "-o", output.path]
do {
    try iconutil.run()
} catch {
    fail("could not run iconutil: \(error.localizedDescription)")
}
iconutil.waitUntilExit()
if iconutil.terminationStatus != 0 { fail("iconutil exited with \(iconutil.terminationStatus)") }
print("Wrote \(output.path)")
