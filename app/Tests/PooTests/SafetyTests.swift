import XCTest
@testable import Poo

final class SafetyTests: XCTestCase {
    private func item(_ id: String, group: String = "Rust", bucket: String = "build", tier: String = "cold",
                      action: String = "delete", bytes: UInt64 = 100, safeguards: [String]? = nil,
                      risks: [[String: String]] = []) throws -> Item {
        var obj: [String: Any] = [
            "id": id, "path": "/tmp/\(id)", "name": id, "rule": "r", "bucket": bucket, "group": group,
            "bytes": bytes, "total_bytes": bytes, "files": 1, "tier": tier, "cost": "rebuild",
            "reasons": ["old"], "rebuild": "cargo build", "action": ["kind": action], "risks": risks,
        ]
        if let safeguards { obj["safeguards"] = safeguards }
        return try JSONDecoder().decode(Item.self, from: JSONSerialization.data(withJSONObject: obj))
    }

    func testSafeguardsGroupAcrossCounts() throws {
        let items = [
            try item("a", action: "worktree-remove", safeguards: ["Backs up 3 ignored config files first", "Its branch stays"]),
            try item("b", action: "worktree-remove", safeguards: ["Backs up 1 ignored config files first", "Its branch stays"]),
            try item("c"),
        ]
        let lines = SafeguardSummary.lines(for: items)
        XCTAssertEqual(lines.count, 2)
        let wt = try XCTUnwrap(lines.first { $0.title == "2 worktrees" })
        XCTAssertEqual(wt.detail, "Backs up ignored config files first · Its branch stays")
        XCTAssertTrue(wt.keepsBackup)
        XCTAssertEqual(lines.first { $0.id != wt.id }?.detail, "Deleted permanently; rebuild with cargo build")
    }

    func testDisabledBackupDoesNotPromiseRecovery() throws {
        for warning in [
            "Discards uncommitted work (backup.stash_dirty is off)",
            "Loses detached commits (backup.rescue_branches is off; they dangle until git gc)",
            "Erases ignored files no rule explains (notes/); with backup.ignored_data on, poo backs them up first",
        ] {
            var wt = try item("a", action: "worktree-remove", safeguards: ["Its branch stays", warning])
            XCTAssertEqual(wt.comesBack, warning)
            let line = try XCTUnwrap(SafeguardSummary.lines(for: [wt]).first)
            XCTAssertFalse(line.keepsBackup)
            XCTAssertEqual(line.symbol, "exclamationmark.triangle")
            XCTAssertEqual(SafeguardSummary.symbol(for: warning, rebuild: wt.rebuild), line.symbol)
            wt.safeguards?.append("Backs up 3 ignored config files first")
            let mixed = try XCTUnwrap(SafeguardSummary.lines(for: [wt]).first)
            XCTAssertTrue(mixed.keepsBackup)
            XCTAssertEqual(mixed.symbol, line.symbol)
        }
    }

    func testNormalizeMatchesTheRegexItReplaced() {
        let cases = ["Backs up 3 files", "Backs up 12  ignored files first.", "x2 3 y", "1 2 z", "v1.2 3x", "stash 3", "a 3b c", "", "...", "Its branch stays."]
        for c in cases {
            var want = c.replacingOccurrences(of: #"\b\d+\s+"#, with: "", options: .regularExpression)
            while want.hasSuffix(".") { want.removeLast() }
            XCTAssertEqual(SafeguardSummary.normalize(c), want, c)
        }
    }

    func testModesAcceptOldAndNewLevels() throws {
        XCTAssertEqual(CleanMode(level: "force"), .inUse)
        XCTAssertEqual(CleanMode(level: "in-use"), .inUse)
        XCTAssertEqual(CleanMode(level: "danger"), .dangerous)
        let i = try item("x", risks: [["tag": "recent", "level": "in-use", "message": "m"]])
        XCTAssertEqual(CleanMode.needed(for: [i]), .inUse)
        XCTAssertEqual(CleanMode.inUse.flag, "--include-in-use")
        XCTAssertEqual(CleanMode.dangerous.flag, "--dangerously-include-protected")
    }

    /// The panel's button counts what one click cleans, not everything that is not in use.
    func testPanelTotalLeavesOutWhatNeedsAReview() throws {
        let checkout = [["tag": "whole-checkout", "level": "in-use", "message": "removes the whole checkout"]]
        let items = [
            try item("rust", bytes: 300),
            try item("landed", group: "Worktrees", bucket: "worktrees", action: "worktree-remove", bytes: 200),
            try item("quiet", group: "Worktrees", bucket: "worktrees", tier: "idle", action: "worktree-remove", bytes: 500, risks: checkout),
            // Below the CLI's safety floor: kept, whatever its age.
            try item("outside", tier: "protected", bytes: 900, risks: [["tag": "safety-floor", "level": "dangerous", "message": "outside your home and temp folders"]]),
        ]
        let bucket = { (id: String) in
            BucketSummary(id: id, name: id, order: 0, color: "#000000", symbol: "folder", description: "", hidden: false, report_only: nil,
                          bytes: 1, count: 1, tiers: [:], groups: [])
        }
        let report = try report(items: items, buckets: [bucket("build"), bucket("worktrees")])
        let quick = CleanMode.safe.allowed(in: items.filter { $0.status == .notInUse })
        XCTAssertEqual(quick.map(\.id), ["rust", "landed"])
        let areas = AreaSummary.notInUse(report, only: Set(quick.map(\.id)))
        XCTAssertEqual(areas.map(\.reclaim), [300, 200])
        XCTAssertEqual(areas.map(\.count), [1, 1])
        // The overview still shows all of it, for the review sheet.
        XCTAssertEqual(AreaSummary.notInUse(report).reduce(0) { $0 + $1.reclaim }, 1000)
    }

    private func report(items: [Item], buckets: [BucketSummary]) throws -> Report {
        let enc = JSONEncoder()
        let obj: [String: Any] = [
            "schema": 2, "version": "0", "scanned_at": 1, "duration_ms": 1, "roots": [String](), "warnings": [String](), "projects": [Any](), "plans": [Any](),
            "total_bytes": 1, "disk": ["total": 10_000, "free": 100, "used": 9_900],
            "items": try JSONSerialization.jsonObject(with: enc.encode(items)),
            "buckets": try JSONSerialization.jsonObject(with: enc.encode(buckets)),
        ]
        return try JSONDecoder().decode(Report.self, from: JSONSerialization.data(withJSONObject: obj))
    }

    func testResultSaysWhatStayedAndWhy() throws {
        func result(_ rows: [(String, String, String?)], dry: Bool = false) -> CleanResult {
            let results = rows.map { CleanItemResult(id: $0.0, path: "/tmp/\($0.0)", name: $0.0, status: $0.1, bytes: 1, reason: $0.2, warnings: nil, notes: nil) }
            return CleanResult(dry_run: dry, freed_bytes: 0, cleaned: rows.filter { $0.1 == "cleaned" }.count, skipped: rows.filter { $0.1 == "skipped" }.count,
                               failed: rows.filter { $0.1 == "failed" }.count, disk_free_after: 1, results: results)
        }
        let none = result([
            ("a", "skipped", "outside your home and temp folders (needs --dangerously-include-protected)"),
            ("b", "skipped", "in use right now; add --include-in-use to clean it anyway"),
            ("c", "skipped", "outside your home and temp folders (needs --dangerously-include-protected)"),
            ("d", "failed", "permission denied"),
        ])
        XCTAssertTrue(none.cleanedNothing)
        XCTAssertEqual(none.stayed.map(\.reason), ["outside your home and temp folders", "in use right now", "permission denied"])
        XCTAssertEqual(none.stayed.map(\.names), [["a", "c"], ["b"], ["d"]])
        XCTAssertFalse(result([("a", "cleaned", nil), ("b", "skipped", "in use")]).cleanedNothing)
        XCTAssertFalse(result([("a", "skipped", "in use")], dry: true).cleanedNothing)
        XCTAssertFalse(result([]).cleanedNothing)
    }

    func testThresholds() {
        XCTAssertEqual(LowDiskGuard.parseThreshold("20G", total: 0), 20_000_000_000)
        XCTAssertEqual(LowDiskGuard.parseThreshold("500MB", total: 0), 500_000_000)
        XCTAssertEqual(LowDiskGuard.parseThreshold("10%", total: 1_000), 100)
        XCTAssertNil(LowDiskGuard.parseThreshold("lots", total: 0))
    }

    func testBackupConfigDecodesPartial() throws {
        let c = try JSONDecoder().decode(BackupConfig.self, from: Data(#"{"use_trash": true}"#.utf8))
        XCTAssertEqual(c.use_trash, true)
        XCTAssertNil(c.auto_prune_days)
        let list = try JSONDecoder().decode(BackupList.self, from: Data(#"{"backups":[{"id":"a","at":1,"kind":"stash","repo":"/r","ref":"poo: x"}]}"#.utf8))
        XCTAssertEqual(list.backups.first?.symbol, "tray.and.arrow.down")
    }
}
