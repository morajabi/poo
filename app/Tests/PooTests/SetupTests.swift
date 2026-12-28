import XCTest
@testable import Poo

final class SetupTests: XCTestCase {
    func testProjectsCountOnlyInsideTheirRoot() {
        XCTAssertTrue(Onboarding.path("/Users/a/dev/app", isIn: "/Users/a/dev"))
        XCTAssertTrue(Onboarding.path("/Users/a/dev", isIn: "/Users/a/dev/"))
        XCTAssertFalse(Onboarding.path("/Users/a/dev2/app", isIn: "/Users/a/dev"))
        XCTAssertTrue(Onboarding.path(NSHomeDirectory() + "/code/x", isIn: "~/code"))
    }

    private func run(_ freed: UInt64, message: String = "", low: Bool? = nil, at: Int64 = 1_000_000, status: String = "ran") -> ScheduleRun {
        ScheduleRun(at: at, status: status, freed_bytes: freed, cleaned: 1, skipped: 0, message: message, still_low: low)
    }

    private func body(_ run: ScheduleRun, before: ScheduleRun? = nil) -> String? {
        LowDiskGuard.notice(run, before: before, free: 15_000_000_000)?.body
    }

    func testGuardNotificationSaysWhenItWentFurther() {
        let used = "less than 5.00 GB free after cleaning what nothing uses, so it also cleaned items in use"
        XCTAssertEqual(body(run(1000, message: used))?.hasSuffix("They come back with the next build or download."), true)
        // A snapshot or read-only note is not an escalation, and neither is leaving things alone.
        for message in ["", "local snapshots hold some of it", "still below 20G; the rest is in use or needs your OK, so it stays"] {
            XCTAssertEqual(body(run(2_000_000_000, message: message))?.contains("caches you use"), false)
        }
    }

    func testGuardNotifiesOnlyWhenItSaysSomething() {
        XCTAssertNil(body(run(1_052_672)), "1 MB is not worth one")
        XCTAssertNil(body(run(2_000_000_000, status: "not-needed")))
        // Staying low is said once, not on every run.
        let first = run(0, low: true)
        XCTAssertEqual(LowDiskGuard.notice(first, before: nil, free: 1)?.title, "Space is still low")
        XCTAssertNil(body(run(0, low: true, at: first.at + 3600), before: first))
        XCTAssertEqual(body(run(2_000_000_000, low: true, at: first.at + 3600), before: first)?.contains("needs your OK"), false)
        XCTAssertNotNil(body(run(0, low: true, at: first.at + 3 * 86_400), before: first))
    }

    private func guardEntry(_ json: String) throws -> ScheduleEntry {
        try JSONDecoder().decode(ScheduleEntry.self, from: Data(json.utf8))
    }

    func testGuardSettingsKeepTheNumbersInOrder() throws {
        let total: UInt64 = 500_000_000_000
        let e = try guardEntry(#"{"schedule": {"id": "guard", "plan": "emergency", "every": "15m", "when_free_below": "5G", "target_free": "20G", "clean_in_use_until_free": "10G", "enabled": true}, "effective": {"clean_in_use_when_free_below": "5G", "clean_in_use_until_free": "10G", "wait_if_nothing_to_clean": "1h", "notify_min_freed": "100M"}}"#)
        // One change is one setting; the rest of the guard stays.
        XCTAssertEqual(GuardSettings.changes(.clean_in_use_when_free_below, to: "never", e, total: total), [.init(key: .clean_in_use_when_free_below, value: "never")])
        XCTAssertEqual(GuardSettings.changes(.when_free_below, to: "10G", e, total: total), [.init(key: .when_free_below, value: "10G")])
        // Unless the CLI would refuse the result.
        XCTAssertEqual(GuardSettings.changes(.when_free_below, to: "30G", e, total: total), [.init(key: .when_free_below, value: "30G"), .init(key: .target_free, value: "50G")])
        XCTAssertEqual(GuardSettings.changes(.clean_in_use_when_free_below, to: "10G", e, total: total), [.init(key: .clean_in_use_when_free_below, value: "10G"), .init(key: .clean_in_use_until_free, value: "default")])
        XCTAssertEqual(GuardSettings.options(.clean_in_use_when_free_below, e, total: total), ["never", "1G", "2G", "5G"], "never more than the trigger")
        XCTAssertEqual(GuardSettings.options(.clean_in_use_until_free, e, total: total), ["5G", "10G", "15G", "20G"])
    }

    func testGuardSettingsShowWhatSomeoneElseSet() throws {
        let e = try guardEntry(#"{"schedule": {"id": "guard", "plan": "emergency", "every": "1h", "when_free_below": "12%", "target_free": "25%", "clean_in_use_when_free_below": "never", "wait_if_nothing_to_clean": "45m", "enabled": true}, "effective": {"clean_in_use_when_free_below": "never", "wait_if_nothing_to_clean": "45m", "notify_min_freed": "100M"}}"#)
        XCTAssertEqual(GuardSettings.value(.clean_in_use_when_free_below, e), "never")
        XCTAssertTrue(GuardSettings.options(.when_free_below, e, total: 500_000_000_000).contains("12%"))
        XCTAssertEqual(GuardSettings.options(.wait_if_nothing_to_clean, e, total: 1).last, "45m")
        XCTAssertEqual(["5G", "500M", "12%", "0"].map(GuardSettings.label), ["5 GB", "500 MB", "12%", "0"])
        XCTAssertTrue(GuardSettings.duration("45m").contains("45") && GuardSettings.duration("soon") == "soon")
        // An older CLI says less: the preset's numbers show.
        let old = try guardEntry(#"{"schedule": {"id": "guard", "plan": "emergency", "every": "15m", "when_free_below": "20G", "enabled": true}}"#)
        XCTAssertEqual([.clean_in_use_when_free_below, .clean_in_use_until_free, .wait_if_nothing_to_clean].map { GuardSettings.value($0, old) }, ["5G", "10G", "1h"])
    }

    func testGuardNotifiesFromTheSizeYouChose() {
        XCTAssertNil(LowDiskGuard.notice(run(2_000_000_000), before: nil, free: 1, from: 5_000_000_000))
        XCTAssertNotNil(LowDiskGuard.notice(run(1000), before: nil, free: 1, from: 0))
        XCTAssertNil(LowDiskGuard.notice(run(0), before: nil, free: 1, from: 0), "nothing freed")
    }
}
