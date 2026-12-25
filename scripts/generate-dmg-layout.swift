import CoreGraphics
import CoreText
import Darwin
import Foundation
import ImageIO

private let canvasWidth = 660
private let canvasHeight = 400
private let windowHeight = 428
private let iconSize = 120.0
private let appIconX: UInt32 = 180
private let appsIconX: UInt32 = 480
private let iconCenterY: UInt32 = 188
private let hiddenIconX: UInt32 = 180
private let hiddenIconY: UInt32 = 620
private let hfsEpochOffset: TimeInterval = 2_082_844_800

private func fail(_ message: String) -> Never {
    FileHandle.standardError.write(Data("generate-dmg-layout: \(message)\n".utf8))
    exit(1)
}

private func srgbColor(_ r: Int, _ g: Int, _ b: Int, _ a: CGFloat = 1.0) -> CGColor {
    guard let space = CGColorSpace(name: CGColorSpace.sRGB),
        let color = CGColor(
            colorSpace: space,
            components: [CGFloat(r) / 255.0, CGFloat(g) / 255.0, CGFloat(b) / 255.0, a]
        )
    else {
        fail("failed to create sRGB CGColor")
    }
    return color
}

private func cgY(fromTop topY: CGFloat) -> CGFloat {
    CGFloat(canvasHeight) - topY
}

private func captionFont(size: CGFloat) -> CTFont {
    let base =
        CTFontCreateUIFontForLanguage(.system, size, nil)
        ?? CTFontCreateWithName("HelveticaNeue" as CFString, size, nil)
    let traits: [CFString: Any] = [kCTFontWeightTrait: 0.23]
    let descriptor = CTFontDescriptorCreateWithAttributes(
        [kCTFontTraitsAttribute: traits] as CFDictionary
    )
    return CTFontCreateCopyWithAttributes(base, size, nil, descriptor)
}

private func renderBackgroundPNG(scale: Int, outputURL: URL) {
    let pixelWidth = canvasWidth * scale
    let pixelHeight = canvasHeight * scale
    guard let colorSpace = CGColorSpace(name: CGColorSpace.sRGB),
        let context = CGContext(
            data: nil,
            width: pixelWidth,
            height: pixelHeight,
            bitsPerComponent: 8,
            bytesPerRow: 0,
            space: colorSpace,
            bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
        )
    else {
        fail("failed to create \(pixelWidth)x\(pixelHeight) bitmap context")
    }

    context.setShouldAntialias(true)
    context.setAllowsAntialiasing(true)
    context.setShouldSmoothFonts(true)
    context.interpolationQuality = .high
    context.scaleBy(x: CGFloat(scale), y: CGFloat(scale))

    // Pure #FFFFFF fill across every edge pixel prevents overscroll seams in Finder.
    context.setFillColor(srgbColor(0xFF, 0xFF, 0xFF))
    context.fill(CGRect(x: 0, y: 0, width: canvasWidth, height: canvasHeight))

    let arrowY = cgY(fromTop: CGFloat(iconCenterY))
    let arrowStartX: CGFloat = 312.0
    let arrowTipX: CGFloat = 348.0
    let wingSpan: CGFloat = 9.0

    context.saveGState()
    context.setStrokeColor(srgbColor(0x98, 0xA0, 0xAB))
    context.setLineWidth(2.25)
    context.setLineCap(.round)
    context.setLineJoin(.round)

    context.beginPath()
    context.move(to: CGPoint(x: arrowStartX, y: arrowY))
    context.addLine(to: CGPoint(x: arrowTipX - 1.0, y: arrowY))
    context.strokePath()

    context.beginPath()
    context.move(to: CGPoint(x: arrowTipX - wingSpan, y: arrowY + wingSpan))
    context.addLine(to: CGPoint(x: arrowTipX, y: arrowY))
    context.addLine(to: CGPoint(x: arrowTipX - wingSpan, y: arrowY - wingSpan))
    context.strokePath()
    context.restoreGState()

    let caption = "Drag Pigeon to Applications"
    let attributes: [NSAttributedString.Key: Any] = [
        NSAttributedString.Key(rawValue: kCTFontAttributeName as String): captionFont(size: 12.5),
        NSAttributedString.Key(rawValue: kCTForegroundColorAttributeName as String): srgbColor(
            0x8A, 0x90, 0x99),
    ]
    let attributed = NSAttributedString(string: caption, attributes: attributes)
    let line = CTLineCreateWithAttributedString(attributed)
    var ascent: CGFloat = 0
    var descent: CGFloat = 0
    var leading: CGFloat = 0
    let lineWidth = CGFloat(CTLineGetTypographicBounds(line, &ascent, &descent, &leading))
    let textX = ((CGFloat(canvasWidth) - lineWidth) / 2.0).rounded()
    let textBaselineY = cgY(fromTop: 346.0)

    context.saveGState()
    context.textMatrix = .identity
    context.textPosition = CGPoint(x: textX, y: textBaselineY)
    CTLineDraw(line, context)
    context.restoreGState()

    guard let image = context.makeImage() else {
        fail("failed to capture CGImage for \(outputURL.path)")
    }
    guard
        let destination = CGImageDestinationCreateWithURL(
            outputURL as CFURL, "public.png" as CFString, 1, nil)
    else {
        fail("failed to open PNG destination at \(outputURL.path)")
    }
    let dpi = 72 * scale
    let properties: [CFString: Any] = [
        kCGImagePropertyDPIWidth: dpi,
        kCGImagePropertyDPIHeight: dpi,
    ]
    CGImageDestinationAddImage(destination, image, properties as CFDictionary)
    if !CGImageDestinationFinalize(destination) {
        fail("failed to finalize PNG at \(outputURL.path)")
    }
}

private func runRenderBackground(outDirPath: String) {
    let outDir = URL(fileURLWithPath: outDirPath, isDirectory: true)
    do {
        try FileManager.default.createDirectory(at: outDir, withIntermediateDirectories: true)
    } catch {
        fail("could not create \(outDir.path): \(error.localizedDescription)")
    }
    renderBackgroundPNG(scale: 1, outputURL: outDir.appendingPathComponent("background.png"))
    renderBackgroundPNG(scale: 2, outputURL: outDir.appendingPathComponent("background@2x.png"))
}

private extension Data {
    mutating func appendBE(_ value: UInt16) {
        append(UInt8((value >> 8) & 0xFF))
        append(UInt8(value & 0xFF))
    }

    mutating func appendBE(_ value: Int16) {
        appendBE(UInt16(bitPattern: value))
    }

    mutating func appendBE(_ value: UInt32) {
        append(UInt8((value >> 24) & 0xFF))
        append(UInt8((value >> 16) & 0xFF))
        append(UInt8((value >> 8) & 0xFF))
        append(UInt8(value & 0xFF))
    }

    mutating func appendASCII(_ string: String) {
        guard let bytes = string.data(using: .ascii) else {
            fail("non-ASCII four-char code: \(string)")
        }
        append(bytes)
    }

    mutating func appendPascalString(_ string: String, fixedLength: Int) {
        let maxChars = fixedLength - 1
        let raw = Data(string.utf8.prefix(maxChars))
        append(UInt8(raw.count))
        append(raw)
        if raw.count < maxChars {
            append(Data(count: maxChars - raw.count))
        }
    }

    mutating func appendUTF16BE(_ string: String) {
        for unit in string.utf16 {
            appendBE(unit)
        }
    }
}

private func inodeNumber(atPath path: String) -> UInt32 {
    var info = stat()
    guard stat(path, &info) == 0 else {
        fail("stat failed for \(path): \(String(cString: strerror(errno)))")
    }
    return UInt32(truncatingIfNeeded: info.st_ino)
}

private func hfsTimestamp(from date: Date?) -> UInt32 {
    let unix = (date ?? Date()).timeIntervalSince1970
    let hfs = max(0.0, unix + hfsEpochOffset)
    return UInt32(clamping: Int64(hfs.rounded(.down)))
}

private func buildAliasV2(
    volumeName: String,
    volumeCreateDate: UInt32,
    parentName: String,
    parentCNID: UInt32,
    fileName: String,
    fileCNID: UInt32,
    fileCreateDate: UInt32
) -> Data {
    var data = Data()
    data.appendBE(UInt32(0))
    let sizeOffset = data.count
    data.appendBE(UInt16(0))
    data.appendBE(UInt16(2))
    data.appendBE(UInt16(0))
    data.appendPascalString(volumeName, fixedLength: 28)
    data.appendBE(volumeCreateDate)
    data.appendASCII("H+")
    data.appendBE(UInt16(5))
    data.appendBE(parentCNID)
    data.appendPascalString(fileName, fixedLength: 64)
    data.appendBE(fileCNID)
    data.appendBE(fileCreateDate)
    data.appendBE(UInt32(0))
    data.appendBE(UInt32(0))
    data.appendBE(Int16(-1))
    data.appendBE(Int16(-1))
    data.appendBE(UInt32(0x0000_0D02))
    data.appendBE(UInt16(0))
    data.append(Data(count: 10))

    func appendExtra(tag: Int16, payload: Data) {
        data.appendBE(tag)
        data.appendBE(UInt16(payload.count))
        data.append(payload)
        if payload.count % 2 != 0 {
            data.append(0)
        }
    }

    appendExtra(tag: 0, payload: Data(parentName.utf8))

    var cnidList = Data()
    cnidList.appendBE(parentCNID)
    appendExtra(tag: 1, payload: cnidList)

    appendExtra(tag: 2, payload: Data("\(volumeName):\(parentName):\(fileName)".utf8))

    var unicodeFile = Data()
    unicodeFile.appendBE(UInt16(fileName.utf16.count))
    unicodeFile.appendUTF16BE(fileName)
    appendExtra(tag: 14, payload: unicodeFile)

    var unicodeVolume = Data()
    unicodeVolume.appendBE(UInt16(volumeName.utf16.count))
    unicodeVolume.appendUTF16BE(volumeName)
    appendExtra(tag: 15, payload: unicodeVolume)

    appendExtra(tag: 18, payload: Data("/\(parentName)/\(fileName)".utf8))
    appendExtra(tag: 19, payload: Data("/".utf8))

    data.appendBE(Int16(-1))
    data.appendBE(UInt16(0))

    let totalSize = UInt16(data.count)
    data[sizeOffset] = UInt8((totalSize >> 8) & 0xFF)
    data[sizeOffset + 1] = UInt8(totalSize & 0xFF)
    return data
}

private enum DSStoreValue {
    case long(UInt32)
    case type(String)
    case blob(Data)
}

private struct DSStoreRecord {
    let filename: String
    let code: String
    let value: DSStoreValue

    func encoded() -> Data {
        var data = Data()
        data.appendBE(UInt32(filename.utf16.count))
        data.appendUTF16BE(filename)
        data.appendASCII(code)
        switch value {
        case .long(let number):
            data.appendASCII("long")
            data.appendBE(number)
        case .type(let fourCC):
            data.appendASCII("type")
            data.appendASCII(fourCC)
        case .blob(let payload):
            data.appendASCII("blob")
            data.appendBE(UInt32(payload.count))
            data.append(payload)
        }
        return data
    }
}

private func ilocBlob(x: UInt32, y: UInt32) -> Data {
    var data = Data()
    data.appendBE(x)
    data.appendBE(y)
    data.appendBE(UInt32(0xFFFF_FFFF))
    data.appendBE(UInt32(0xFFFF_0000))
    return data
}

private func binaryPlist(_ object: Any) -> Data {
    do {
        return try PropertyListSerialization.data(
            fromPropertyList: object, format: .binary, options: 0
        )
    } catch {
        fail("failed to serialize binary plist: \(error.localizedDescription)")
    }
}

private func encodeDSStore(records: [DSStoreRecord]) -> Data {
    // Finder binary-searches B-tree entries by case-insensitive UTF-16 filename, then 4-byte code.
    let sorted = records.sorted { lhs, rhs in
        let leftName = lhs.filename.lowercased().utf16
        let rightName = rhs.filename.lowercased().utf16
        if !leftName.elementsEqual(rightName) {
            return leftName.lexicographicallyPrecedes(rightName)
        }
        return lhs.code < rhs.code
    }

    var leaf = Data()
    leaf.appendBE(UInt32(0))
    leaf.appendBE(UInt32(sorted.count))
    for record in sorted {
        leaf.append(record.encoded())
    }

    var leafWidth = 12
    while (1 << leafWidth) < leaf.count {
        leafWidth += 1
    }
    let leafSize = 1 << leafWidth
    let leafOffset = 1 << leafWidth
    let totalWidth = leafWidth + 1
    let allocatorSpace = 1 << totalWidth

    let rootOffset = 0x0800
    let rootWidth = 11
    let rootSize = 1 << rootWidth

    let dsdbOffset = 0x0040
    let dsdbWidth = 6

    var dsdb = Data()
    dsdb.appendBE(UInt32(2))
    dsdb.appendBE(UInt32(0))
    dsdb.appendBE(UInt32(sorted.count))
    dsdb.appendBE(UInt32(1))
    dsdb.appendBE(UInt32(leafSize))

    var rootBlock = Data()
    rootBlock.appendBE(UInt32(3))
    rootBlock.appendBE(UInt32(0))
    rootBlock.appendBE(UInt32(rootOffset | rootWidth))
    rootBlock.appendBE(UInt32(dsdbOffset | dsdbWidth))
    rootBlock.appendBE(UInt32(leafOffset | leafWidth))
    for _ in 3..<256 {
        rootBlock.appendBE(UInt32(0))
    }
    rootBlock.appendBE(UInt32(1))
    rootBlock.append(UInt8(4))
    rootBlock.appendASCII("DSDB")
    rootBlock.appendBE(UInt32(1))

    var freeLists = Array(repeating: [UInt32](), count: 32)
    freeLists[5] = [0x0020]
    freeLists[7] = [0x0080]
    freeLists[8] = [0x0100]
    freeLists[9] = [0x0200]
    freeLists[10] = [0x0400]
    if leafWidth > 12 {
        for width in 12..<leafWidth {
            freeLists[width] = [UInt32(1 << width)]
        }
    }
    for width in totalWidth...30 {
        freeLists[width] = [UInt32(1 << width)]
    }
    for list in freeLists {
        rootBlock.appendBE(UInt32(list.count))
        for offset in list {
            rootBlock.appendBE(offset)
        }
    }
    guard rootBlock.count <= rootSize else {
        fail("Bud1 root block exceeded \(rootSize) bytes (\(rootBlock.count))")
    }

    // All Bud1 buddy-allocator block offsets are measured from byte 4 after the alignment header.
    var file = Data(count: 4 + allocatorSpace)

    func write(_ bytes: Data, atFileOffset offset: Int) {
        file.replaceSubrange(offset..<(offset + bytes.count), with: bytes)
    }

    var prefix = Data()
    prefix.appendBE(UInt32(1))
    prefix.appendASCII("Bud1")
    prefix.appendBE(UInt32(rootOffset))
    prefix.appendBE(UInt32(rootSize))
    prefix.appendBE(UInt32(rootOffset))
    prefix.append(Data(count: 16))

    write(prefix, atFileOffset: 0)
    write(dsdb, atFileOffset: 4 + dsdbOffset)
    write(rootBlock, atFileOffset: 4 + rootOffset)
    write(leaf, atFileOffset: 4 + leafOffset)
    return file
}

private func runWriteDSStore(mountDirPath: String, appName: String, volumeName: String) {
    let mountURL = URL(fileURLWithPath: mountDirPath, isDirectory: true)
    let bgDirURL = mountURL.appendingPathComponent(".background", isDirectory: true)
    let bgFileURL = bgDirURL.appendingPathComponent("background.tiff", isDirectory: false)
    guard FileManager.default.fileExists(atPath: bgFileURL.path) else {
        fail("missing background image at \(bgFileURL.path)")
    }

    let parentCNID = inodeNumber(atPath: bgDirURL.path)
    let fileCNID = inodeNumber(atPath: bgFileURL.path)
    let volumeValues = try? mountURL.resourceValues(forKeys: [.volumeCreationDateKey])
    let fileValues = try? bgFileURL.resourceValues(forKeys: [.creationDateKey])
    let volumeCreateDate = hfsTimestamp(from: volumeValues?.volumeCreationDate)
    let fileCreateDate = hfsTimestamp(from: fileValues?.creationDate)

    let aliasData = buildAliasV2(
        volumeName: volumeName,
        volumeCreateDate: volumeCreateDate,
        parentName: ".background",
        parentCNID: parentCNID,
        fileName: "background.tiff",
        fileCNID: fileCNID,
        fileCreateDate: fileCreateDate
    )

    let bookmarkData: Data
    do {
        bookmarkData = try bgFileURL.bookmarkData(
            options: .minimalBookmark,
            includingResourceValuesForKeys: nil,
            relativeTo: nil
        )
    } catch {
        fail("failed to create bookmarkData for \(bgFileURL.path): \(error.localizedDescription)")
    }

    let bwsp: [String: Any] = [
        "ContainerShowSidebar": false,
        "PreviewPaneVisibility": false,
        "ShowPathbar": false,
        "ShowSidebar": false,
        "ShowStatusBar": false,
        "ShowTabView": false,
        "ShowToolbar": false,
        "SidebarWidth": 0,
        "WindowBounds": "{{200, 140}, {\(canvasWidth), \(windowHeight)}}",
    ]

    let icvp: [String: Any] = [
        "arrangeBy": "none",
        "backgroundColorBlue": 1.0,
        "backgroundColorGreen": 1.0,
        "backgroundColorRed": 1.0,
        "backgroundImageAlias": aliasData,
        "backgroundType": 2,
        "gridOffsetX": 0.0,
        "gridOffsetY": 0.0,
        "gridSpacing": 100.0,
        "iconSize": iconSize,
        "labelOnBottom": true,
        "showIconPreview": true,
        "showItemInfo": false,
        "textSize": 13.0,
        "viewOptionsVersion": 1,
    ]

    var records: [DSStoreRecord] = [
        DSStoreRecord(filename: ".", code: "bwsp", value: .blob(binaryPlist(bwsp))),
        DSStoreRecord(filename: ".", code: "icvp", value: .blob(binaryPlist(icvp))),
        DSStoreRecord(filename: ".", code: "pBBk", value: .blob(bookmarkData)),
        DSStoreRecord(filename: ".", code: "vSrn", value: .long(1)),
        DSStoreRecord(filename: ".", code: "vstl", value: .type("icnv")),
        DSStoreRecord(
            filename: appName, code: "Iloc", value: .blob(ilocBlob(x: appIconX, y: iconCenterY))),
        DSStoreRecord(
            filename: "Applications", code: "Iloc",
            value: .blob(ilocBlob(x: appsIconX, y: iconCenterY))),
    ]
    for hiddenItem in [".background", ".DS_Store", ".fseventsd", ".metadata_never_index", ".Trashes"]
    {
        records.append(
            DSStoreRecord(
                filename: hiddenItem,
                code: "Iloc",
                value: .blob(ilocBlob(x: hiddenIconX, y: hiddenIconY))
            )
        )
    }

    let dsStoreBytes = encodeDSStore(records: records)
    let outputURL = mountURL.appendingPathComponent(".DS_Store")
    do {
        try dsStoreBytes.write(to: outputURL, options: .atomic)
    } catch {
        fail("failed to write \(outputURL.path): \(error.localizedDescription)")
    }
}

let args = Array(CommandLine.arguments.dropFirst())
guard let command = args.first else {
    fail("usage: generate-dmg-layout.swift <render-bg <out-dir> | write-dsstore <mount-dir> <app-name> <volume-name>>")
}

switch command {
case "render-bg":
    guard args.count == 2 else { fail("usage: render-bg <out-dir>") }
    runRenderBackground(outDirPath: args[1])
case "write-dsstore":
    guard args.count == 4 else { fail("usage: write-dsstore <mount-dir> <app-name> <volume-name>") }
    runWriteDSStore(mountDirPath: args[1], appName: args[2], volumeName: args[3])
default:
    fail("unknown subcommand: \(command)")
}
