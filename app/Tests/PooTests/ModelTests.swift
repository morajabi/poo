import Sparkle
import XCTest
@testable import Poo

final class ModelTests: XCTestCase {
    /// Releases are numbered 0.1.<n> and Sparkle compares CFBundleVersion with its own
    /// comparator, so the patch must order numerically, not as text.
    func testSparkleOrdersReleaseVersions() {
        let c = SUStandardVersionComparator.default
        XCTAssertEqual(c.compareVersion("0.1.9", toVersion: "0.1.10"), .orderedAscending)
        XCTAssertEqual(c.compareVersion("0.1.10", toVersion: "0.2.0"), .orderedAscending)
        XCTAssertEqual(c.compareVersion("0.1.3", toVersion: "0.1.3"), .orderedSame)
    }

    /// Outside a bundled release build (tests, `swift run`) Sparkle must stay off.
    @MainActor func testUpdaterOffWhenUnbundled() {
        XCTAssertFalse(Updater().enabled)
    }

    func testDecodesCachedReport() throws {
        // Decodes the report the CLI wrote, when one exists on this machine.
        guard let data = try? Data(contentsOf: PooCLI.reportURL) else { return }
        let r = try JSONDecoder().decode(Report.self, from: data)
        XCTAssertFalse(r.buckets.isEmpty)
    }

    /// Bucket and plan names from the built-in mod translate through the compiled Core catalog,
    /// keyed by the English the CLI reports; anything else (a renamed bucket) stays as given.
    func testCoreTextTranslatesShippedNamesAndKeepsOthers() throws {
        let catalog = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
            .appendingPathComponent("../../Resources/Core.xcstrings").standardized
        let out = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: out) }
        let p = Process()
        p.executableURL = URL(fileURLWithPath: "/usr/bin/xcrun")
        p.arguments = ["xcstringstool", "compile", catalog.path, "--output-directory", out.path]
        try p.run()
        p.waitUntilExit()
        XCTAssertEqual(p.terminationStatus, 0)
        // A bundle rooted at de.lproj finds Core.strings without picking a language.
        let de = try XCTUnwrap(Bundle(url: out.appendingPathComponent("de.lproj")))
        XCTAssertEqual(localizedCoreText("Build output", bundle: de), "Build-Ausgabe")
        XCTAssertEqual(localizedCoreText("Not in use", bundle: de), "Nicht in Verwendung")
        XCTAssertEqual(localizedCoreText("My builds", bundle: de), "My builds")
    }

    /// Clones make a week's cleans free less than their size, and the weekly label says so.
    @MainActor func testWeeklyFreedCountsWhatClonesReallyFreed() async throws {
        let cli = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        // `Store` runs the CLI on its own too: never leave it to find an installed poo.
        defer { setenv("POO_BIN", "/usr/bin/false", 1); try? FileManager.default.removeItem(at: cli) }
        // A clone, then a line from before history recorded `frees`.
        let at = Int(Date().timeIntervalSince1970)
        let history = #"{"history":[{"at":\#(at),"bytes":6291456,"frees":0},{"at":\#(at),"bytes":3145728}]}"#
        try "#!/bin/sh\n[ \"$1\" = history ] && echo '\(history)'\n".write(to: cli, atomically: true, encoding: .utf8)
        try FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: cli.path)
        setenv("POO_BIN", cli.path, 1)
        guard PooCLI.binary?.path == cli.path else { return XCTFail("not the fake CLI") }

        let store = Store()
        await store.loadHistory()
        XCTAssertEqual(store.freedThisWeek, 9_437_184)
        XCTAssertEqual(store.freedThisWeekText, "At least \(Fmt.bytes(3_145_728)) of \(Fmt.bytes(9_437_184)) freed this week")
    }

    /// A bound is part of the caption's sentence, after its comma.
    func testScheduleCaptionSaysWhatWasSurelyFreed() throws {
        let run = #"{"at":0,"status":"ran","freed_bytes":1000000,"cleaned":1,"skipped":0"#
        let bound = try JSONDecoder().decode(ScheduleRun.self, from: Data((run + #","frees":0}"#).utf8))
        let ago = Fmt.ago(Date(timeIntervalSince1970: 0))
        XCTAssertEqual(bound.caption, "Last ran \(ago), freed at least \(Fmt.bytes(0)) of \(Fmt.bytes(1_000_000))")
        let full = try JSONDecoder().decode(ScheduleRun.self, from: Data((run + "}").utf8))
        XCTAssertEqual(full.caption, "Last ran \(ago), freed \(Fmt.bytes(1_000_000))")
    }

    /// `erasing_bytes` is newer than the app: older CLIs leave it out, and a dry run never erases.
    @MainActor func testCleanResultErasingBytes() throws {
        let base = #"{"dry_run":false,"freed_bytes":1000,"cleaned":2,"skipped":0,"failed":0,"disk_free_after":5000,"results":[]"#
        let old = try JSONDecoder().decode(CleanResult.self, from: Data((base + "}").utf8))
        XCTAssertNil(old.erasing_bytes)
        let new = try JSONDecoder().decode(CleanResult.self, from: Data((base + #","erasing_bytes":400}"#).utf8))
        XCTAssertEqual(new.erasing_bytes, 400)

        let s = CleanSession(items: [], freeBefore: 4000)
        s.finish(new)
        XCTAssertEqual(s.erasingBytes, 400)
        XCTAssertEqual(s.freeAfter, 5000)

        // Only the clone is still erasing. The plain file already freed 100 bytes.
        XCTAssertNil(new.frees)
        let cloned = try JSONDecoder().decode(CleanResult.self, from: Data((base + #","erasing_bytes":400,"erasing_frees":0,"frees":100}"#).utf8))
        XCTAssertEqual(cloned.frees, 100)
        let c = CleanSession(items: [], freeBefore: 4000)
        c.finish(cloned)
        XCTAssertEqual(c.erasingBytes, 0)

        var dry = new
        dry.dry_run = true
        let d = CleanSession(items: [], freeBefore: 4000)
        d.finish(dry)
        XCTAssertEqual(d.erasingBytes, 0)
        XCTAssertNil(d.freeAfter)
    }
}
