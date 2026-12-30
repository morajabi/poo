import Foundation
import UserNotifications

/// Watches free space while the app runs. When the "guard" schedule is on and free space
/// drops below its threshold, it asks the CLI to run that schedule (as often as its `every` and
/// `wait_if_nothing_to_clean` allow, counted with the scheduler's runs) and posts a friendly notification about what it freed.
@MainActor
final class LowDiskGuard {
    private unowned let store: Store
    private var task: Task<Void, Never>?
    private var lastRun: Date?
    /// The low-space notification went out; it re-arms once space recovers.
    private var notifiedLow = false
    private static let minInterval: TimeInterval = 15 * 60

    init(store: Store) { self.store = store }

    func start() {
        guard task == nil, ProcessInfo.processInfo.environment["POO_NO_GUARD"] == nil else { return }
        task = Task { [weak self] in
            while !Task.isCancelled {
                await self?.tick()
                try? await Task.sleep(for: .seconds(60))
            }
        }
    }

    /// Free bytes on the home volume, read off the main thread.
    nonisolated static func freeSpace() async -> (free: UInt64, total: UInt64)? {
        await Task.detached(priority: .utility) {
            let url = URL(fileURLWithPath: NSHomeDirectory())
            guard let v = try? url.resourceValues(forKeys: [.volumeAvailableCapacityForImportantUsageKey, .volumeTotalCapacityKey]),
                  let free = v.volumeAvailableCapacityForImportantUsage else { return nil }
            return (UInt64(max(0, free)), UInt64(max(0, v.volumeTotalCapacity ?? 0)))
        }.value
    }

    /// Parses "20G", "500M", "1.5T" or "10%" (of `total`) into bytes.
    nonisolated static func parseThreshold(_ s: String, total: UInt64) -> UInt64? {
        var t = s.trimmingCharacters(in: .whitespaces).uppercased()
        if t.hasSuffix("%") {
            guard let p = Double(t.dropLast()) else { return nil }
            return UInt64(Double(total) * p / 100)
        }
        if t.hasSuffix("B") { t.removeLast() }
        if t.hasSuffix("I") { t.removeLast() }
        let units: [Character: Double] = ["K": 1e3, "M": 1e6, "G": 1e9, "T": 1e12]
        var mult = 1.0
        if let last = t.last, let u = units[last] { mult = u; t.removeLast() }
        guard let n = Double(t.trimmingCharacters(in: .whitespaces)) else { return nil }
        return UInt64(n * mult)
    }

    private func tick() async {
        guard let (free, total) = await Self.freeSpace() else { return }
        notifyIfLow(free: free, total: total)
        // Once loaded, config.toml changes keep the list current; an empty list stays empty.
        if !store.schedulesLoaded { await store.loadSchedules() }
        guard let g = store.schedules.first(where: { $0.id == "guard" }), g.schedule.enabled,
              let below = g.schedule.when_free_below,
              let threshold = Self.parseThreshold(below, total: total) else {
            store.lowDisk = false
            return
        }
        store.lowDisk = free < threshold
        guard free < threshold, !store.busy, !store.scanning else { return }
        if let lastRun, Date().timeIntervalSince(lastRun) < Self.minInterval { return }
        // The scheduler may have run it a moment ago. What it deleted can still be erasing in
        // the background, so free space does not show it yet.
        await store.loadSchedules()
        let entry = store.schedules.first { $0.id == "guard" }
        let before = entry?.last_run
        let next = entry?.not_before.map { TimeInterval($0) } ?? before.map { TimeInterval($0.at) + Self.minInterval }
        if let next, next > Date().timeIntervalSince1970 { return }
        store.autoCleaning = true
        // The schedule keeps the time of a real run; one that was busy or failed waits here.
        var ran = false
        defer { store.autoCleaning = false; lastRun = ran ? nil : Date() }
        // This run's own numbers: the schedule's last run is an older one when this one was
        // busy or not needed.
        let run: ScheduleRun
        do {
            run = try await PooCLI.json(ScheduleRun.self, ["schedule", "run", "guard"])
            ran = run.status == "ran"
        } catch {
            store.error = String(localized: "The low-disk guard couldn't clean: \(error.localizedDescription)")
            return
        }
        await store.loadSchedules()
        await store.reloadCachedReport()
        await store.loadHistory()
        await store.scan()
        let after = await Self.freeSpace()?.free ?? free
        store.lowDisk = after < threshold
        let least = GuardSettings.value(.notify_min_freed, entry)
        if store.notifyCleans, g.schedule.notify != false, let n = Self.notice(run, before: before, free: after, from: Self.parseThreshold(least, total: total)) {
            Self.notify(title: n.title, body: n.body)
        }
    }

    /// The notification after a run, if it is worth one: it freed `notify_min_freed` or more, had to go
    /// past what nothing uses, or for the first time could not get back above the threshold.
    /// The scheduler decides the same way (`schedule::notice`).
    nonisolated static func notice(_ run: ScheduleRun, before: ScheduleRun?, free: UInt64, from: UInt64? = nil) -> (title: String, body: String)? {
        // The CLI notes in the run's message when it also cleaned items in use.
        let tookInUse = run.message?.contains("items in use") == true
        let freed = run.freed_bytes >= (tookInUse ? 1 : max(1, from ?? 100_000_000))
        let saidLow = before.map { $0.still_low == true && run.at - $0.at < 86_400 } ?? false
        let newlyLow = run.still_low == true && !saidLow
        guard run.status == "ran", freed || newlyLow else { return nil }
        var body = String(localized: "\(Fmt.bytes(free)) free now.")
        if tookInUse {
            body += " " + String(localized: "Space was still very low, so it also cleaned builds and caches you use. They come back with the next build or download.")
        } else if newlyLow {
            body += " " + String(localized: "The rest is in use or needs your OK, so Poo leaves it.")
        }
        return (freed ? String(localized: "Freed \(Fmt.bytes(run.freed_bytes))") : String(localized: "Space is still low"), body)
    }

    /// `[menubar] notify`: one calm note per crossing below the threshold, no alarms.
    private func notifyIfLow(free: UInt64, total: UInt64) {
        guard store.menubar.notify, let t = store.menubar.threshold(total: total) else { return }
        if free < t, !notifiedLow {
            notifiedLow = true
            let safe = store.report.map { $0.plan("stale")?.bytes ?? $0.notInUseBytes } ?? 0
            Self.notify(title: String(localized: "Space is getting low"),
                        body: safe > 0
                            ? String(localized: "\(Fmt.bytes(free)) free. \(Fmt.bytes(safe)) of builds and caches nothing is using can go safely.")
                            : String(localized: "\(Fmt.bytes(free)) free. Nothing Poo tracks is safe to clean right now."))
        } else if free > t + 2_000_000_000 {
            notifiedLow = false
        }
    }

    /// Posts a local notification. Only works from a bundled app (not `swift run`).
    static func notify(title: String, body: String) {
        guard Bundle.main.bundleIdentifier != nil else { return }
        let center = UNUserNotificationCenter.current()
        center.requestAuthorization(options: [.alert, .sound]) { granted, _ in
            guard granted else { return }
            let content = UNMutableNotificationContent()
            content.title = title
            content.body = body
            center.add(UNNotificationRequest(identifier: UUID().uuidString, content: content, trigger: nil))
        }
    }
}
