import Foundation
import SwiftUI

// Mirrors the JSON contract of `poo` (src/model.rs). Unknown fields are ignored.

enum Tier: String, Codable, CaseIterable, Identifiable {
    case junk, cold, idle, warm, hot, review, protected
    var id: String { rawValue }

    /// The CLI's status word (`poo ls --tier`), for agent prompts, which stay English.
    var cliWord: String {
        switch self {
        case .junk: return "junk"
        case .cold: return "unused"
        case .idle: return "idle"
        case .warm: return "in-use"
        case .hot: return "active-now"
        case .review: return "check-first"
        case .protected: return "kept"
        }
    }

    var label: String {
        switch self {
        case .junk: return String(localized: "Junk")
        case .cold: return String(localized: "Unused")
        case .idle: return String(localized: "Idle")
        case .warm: return String(localized: "In use")
        case .hot: return String(localized: "Active now")
        case .review: return String(localized: "Check first")
        case .protected: return String(localized: "Kept")
        }
    }

    /// Calm colors: cleanable tiers share a soft green/teal family, in-use tiers are neutral.
    var color: Color {
        switch self {
        case .junk: return Color(red: 0.20, green: 0.62, blue: 0.50)
        case .cold: return .teal
        case .idle: return Color(red: 0.30, green: 0.62, blue: 0.62)
        case .warm, .hot, .protected: return .secondary
        case .review: return Color(red: 0.33, green: 0.52, blue: 0.85)
        }
    }

    var symbol: String? {
        switch self {
        case .protected: return "lock.fill"
        case .hot: return "bolt.fill"
        default: return nil
        }
    }

    var explanation: String {
        switch self {
        case .junk: return String(localized: "Leftovers nothing needs. Nothing to rebuild.")
        case .cold: return String(localized: "Unused for days, orphaned, or its work already landed. Safe to clean.")
        case .idle: return String(localized: "Nothing is using it right now. Costs a rebuild if you come back.")
        case .warm: return String(localized: "You are working with this. Poo leaves it alone unless you include items in use.")
        case .hot: return String(localized: "A build or app is using this right now. Poo leaves it alone.")
        case .review: return String(localized: "Poo isn't sure about this one. Take a look before cleaning.")
        case .protected: return String(localized: "Kept on purpose. Poo never cleans it on its own.")
        }
    }

    var status: ItemStatus {
        switch self {
        case .junk, .cold, .idle: return .notInUse
        case .warm, .hot: return .inUse
        case .review, .protected: return .needsLook
        }
    }

    var rank: Int { Tier.allCases.firstIndex(of: self) ?? 0 }
}

/// The three plain-language states the app shows instead of seven tiers.
enum ItemStatus: String, CaseIterable, Identifiable, Hashable {
    case notInUse, inUse, needsLook
    var id: String { rawValue }

    var label: String {
        switch self {
        case .notInUse: return String(localized: "Not in use")
        case .inUse: return String(localized: "In use")
        case .needsLook: return String(localized: "Check first")
        }
    }

    var symbol: String {
        switch self {
        case .notInUse: return "moon.zzz"
        case .inUse: return "hammer"
        case .needsLook: return "eye"
        }
    }

    var tiers: [Tier] { Tier.allCases.filter { $0.status == self } }
}

struct DiskInfo: Codable, Hashable {
    var total: UInt64
    var free: UInt64
    var used: UInt64
    var usedFraction: Double { total > 0 ? Double(used) / Double(total) : 0 }
}

struct GroupSummary: Codable, Hashable, Identifiable {
    var name: String
    var bytes: UInt64
    var count: Int
    var id: String { name }
}

/// Bucket and plan names and descriptions from the built-in mod (rules/core/*.toml), translated
/// at display time from app/Resources/Core.xcstrings, keyed by the English text the CLI reports.
/// A renamed bucket, a mod's own text or wording newer than the catalog shows as the CLI gave it.
func localizedCoreText(_ text: String, bundle: Bundle = .main) -> String {
    bundle.localizedString(forKey: text, value: text, table: "Core")
}

struct BucketSummary: Codable, Hashable, Identifiable {
    var id: String
    var name: String
    var order: Int
    var color: String
    var symbol: String
    var description: String
    var hidden: Bool
    var report_only: Bool?
    var bytes: UInt64
    var count: Int
    var tiers: [String: UInt64]
    var groups: [GroupSummary]

    var displayName: String { localizedCoreText(name) }
    var displayDescription: String { localizedCoreText(description) }
    var swiftColor: Color { Color(hex: color) }
    func bytes(for tier: Tier) -> UInt64 { tiers[tier.rawValue] ?? 0 }
    func bytes(for status: ItemStatus) -> UInt64 { status.tiers.reduce(0) { $0 + bytes(for: $1) } }
    var notInUseBytes: UInt64 { bytes(for: .notInUse) }
}

struct PlanSummary: Codable, Hashable, Identifiable {
    var id: String
    var name: String
    var description: String
    var bytes: UInt64
    /// The part of `bytes` sure to come back; clones share the rest. Older CLIs omit it.
    var frees: UInt64?
    var count: Int
    var target_bytes: UInt64?

    var displayName: String { localizedCoreText(name) }
    var displayDescription: String { localizedCoreText(description) }
}

struct ItemAction: Codable, Hashable {
    var kind: String
    var command: [String]?
}

struct Risk: Codable, Hashable {
    var tag: String
    var level: String
    var message: String

    var mode: CleanMode? { CleanMode(level: level) }
    var isWarning: Bool { (mode ?? .safe) != .safe }
    var isDangerous: Bool { mode == .dangerous }
}

/// How much risk a clean may take; mirrors the CLI's risk levels.
enum CleanMode: String, CaseIterable, Identifiable {
    case safe, inUse = "in-use", dangerous
    var id: String { rawValue }
    var rank: Int { CleanMode.allCases.firstIndex(of: self) ?? 0 }

    /// Accepts the old level names too ("standard", "force", "danger").
    init?(level: String) {
        switch level {
        case "safe", "standard": self = .safe
        case "in-use", "force": self = .inUse
        case "dangerous", "danger": self = .dangerous
        default: return nil
        }
    }

    var label: String {
        switch self {
        case .safe: return String(localized: "Only safe items")
        case .inUse: return String(localized: "Include items in use")
        case .dangerous: return String(localized: "Also include kept items, running builds and data")
        }
    }

    var help: String {
        switch self {
        case .safe: return String(localized: "Cleans only what nothing is using. Anything with a warning is skipped.")
        case .inUse: return String(localized: "Also cleans recently used items and checkouts an agent has open. Check what Poo will save before you clean.")
        case .dangerous: return String(localized: "Also cleans what you keep, data Poo can't recreate, and folders a running build or app is using.")
        }
    }

    var flag: String? {
        switch self {
        case .safe: return nil
        case .inUse: return "--include-in-use"
        case .dangerous: return "--dangerously-include-protected"
        }
    }

    static func needed(for items: [Item]) -> CleanMode {
        items.flatMap { $0.risks ?? [] }.compactMap(\.mode).max { $0.rank < $1.rank } ?? .safe
    }

    /// The CLI only gets the allowed IDs. A checkout would take a skipped
    /// item inside it too, so leave that checkout out of this mode.
    func allowed(in items: [Item]) -> [Item] {
        var blockedParents = Set<Substring>()
        let allowed = items.filter { item in
            if item.isCleanable && (item.risks ?? []).allSatisfy({ ($0.mode ?? .safe).rank <= rank }) {
                return true
            }
            blockedParents.formUnion(item.ancestorPaths)
            return false
        }
        guard !blockedParents.isEmpty else { return allowed }
        return allowed.filter { !$0.takesNested || !blockedParents.contains($0.path[...]) }
    }
}

struct Child: Codable, Hashable {
    var name: String
    var bytes: UInt64
}

struct Item: Codable, Hashable, Identifiable {
    var id: String
    var path: String
    var name: String
    var rule: String
    var bucket: String
    var group: String
    var tags: [String]?
    var bytes: UInt64
    var total_bytes: UInt64
    var files: UInt64
    var last_used: Int64?
    var tier: Tier
    var cost: String
    var reasons: [String]
    var rebuild: String?
    var project: String?
    var repo: String?
    var agent: String?
    var action: ItemAction
    var risks: [Risk]?
    var children: [Child]?
    /// What poo does before or while cleaning this item (backups, stashes, Trash).
    var safeguards: [String]?
    /// Bytes a clean actually returns (APFS private size); clones and hard links share the rest.
    var frees: UInt64?
    /// `frees` including nested items, on the same basis as `total_bytes`.
    var total_frees: UInt64?
    /// Shown for awareness only (iOS backups, snapshots, Messages): poo never cleans it.
    var report_only: Bool?
    /// Where the owner manages it, e.g. an x-apple.systempreferences: URL.
    var manage_url: String?
    /// The rule's tip: what to do about it, often in the owner's own UI.
    var recommend: String?

    var status: ItemStatus { tier.status }
    /// Report-only items are never cleanable, whatever action a CLI attaches.
    var isCleanable: Bool { action.kind != "none" && report_only != true }
    var isVirtual: Bool { path.contains("://") }
    var lastUsedDate: Date? { last_used.map { Date(timeIntervalSince1970: TimeInterval($0)) } }
    var isWorktree: Bool { action.kind == "worktree-remove" }
    /// A cache that leaves nested items in place has equal bytes and total_bytes.
    var takesNested: Bool { isWorktree || total_bytes > bytes }

    fileprivate var ancestorPaths: some Sequence<Substring> {
        sequence(first: path[...]) { current in
            current.lastIndex(of: "/").map { current[..<$0] }
        }.dropFirst()
    }

    var isReportOnly: Bool { report_only == true }
    /// A heavy download Poo marks check first: only ever removed when the user picks it.
    var isBigDownload: Bool { tier == .review && cost == "redownload" && isCleanable }
    /// What cleaning gives back: the APFS private size when the CLI knows it.
    var freeable: UInt64 { frees ?? bytes }
    /// "frees 3.1 GB" is worth showing when sharing makes it differ by 10% and 50 MB.
    var freesDiffers: Bool {
        // The CLI measures private blocks for the item's own files only.
        // Nested build output in a worktree does not imply shared blocks.
        guard let f = frees, bytes == total_bytes else { return false }
        let d = f > total_bytes ? f - total_bytes : total_bytes - f
        return d >= 50_000_000 && Double(d) >= Double(total_bytes) * 0.1
    }

    static func warnsOfLoss(_ safeguard: String) -> Bool {
        let t = safeguard.lowercased()
        return ["discards ", "loses ", "erases ", "stays: poo cannot back up"].contains { t.hasPrefix($0) }
            || t.contains("cannot bring it back")
    }

    /// How a clean comes back, the top question about cleaners: answered from cost, tier and rebuild.
    var comesBack: String {
        if isReportOnly { return String(localized: "Managed by its app") }
        if isWorktree {
            return safeguards?.first(where: Self.warnsOfLoss) ?? String(localized: "Branch and commits stay")
        }
        if group.localizedCaseInsensitiveContains("device support") { return String(localized: "Until you reconnect a device") }
        switch cost {
        case "none": return String(localized: "Nothing to rebuild")
        case "data": return String(localized: "Holds data, can't come back")
        case "redownload":
            if bucket == "deps" { return String(localized: "Until the next install") }
            // Caches you use regrow on their own; cold ones wait until you need them.
            return tier == .warm || tier == .hot || tier == .idle ? String(localized: "Regrows within days") : String(localized: "Until you need it again")
        default:
            return tier == .junk ? String(localized: "Nothing to rebuild") : String(localized: "Until you rebuild")
        }
    }

    /// The most useful one-liner for a row. The age has its own column, so a reason that only
    /// says "last used 3h ago" gives way to what cleaning costs ("Rebuild: cargo build").
    var why: String {
        let r = reasons.first { !$0.hasPrefix("last used") && !$0.hasPrefix("used in the last") }
        if let r { return r }
        if let rebuild { return "\(comesBack) · \(rebuild)" }
        return comesBack
    }
}

extension Collection where Element == Item {
    /// Bytes for each row in the same order, counting separately selected
    /// build output on its own row instead of inside a worktree too.
    var cleanByteShares: [UInt64] { cleanShares(\.total_bytes) }

    private func cleanShares(_ size: (Item) -> UInt64) -> [UInt64] {
        var sizes: [UInt64] = []
        var containers: [Substring: Int] = [:]
        for item in self {
            if item.takesNested { containers[item.path[...]] = sizes.count }
            sizes.append(size(item))
        }
        guard !containers.isEmpty else { return sizes }
        for item in self {
            // Subtract only from the nearest selected container. Its own
            // total already counts this item in the next container up.
            for path in item.ancestorPaths {
                guard let parent = containers[path] else { continue }
                sizes[parent] -= Swift.min(sizes[parent], size(item))
                break
            }
        }
        return sizes
    }

    var cleanBytes: UInt64 { cleanByteShares.reduce(0, +) }
    /// The part of `cleanBytes` sure to come back. An older CLI doesn't say: all of it.
    var cleanFrees: UInt64 { cleanShares { $0.total_frees ?? $0.total_bytes }.reduce(0, +) }
}

struct Project: Codable, Hashable, Identifiable {
    var path: String
    var name: String
    var kind: String
    var repo: String?
    var agent: String?
    var branch: String?
    var stacks: [String]
    var last_activity: Int64?
    var artifact_bytes: UInt64
    var item_count: Int
    var policy: String
    var status: String
    var dirty: Bool?
    var merged: Bool?
    var recency_rank: Int?
    var active: [String]?
    var id: String { path }
}

struct Report: Codable {
    var schema: Int
    var version: String
    var scanned_at: Int64
    var duration_ms: UInt64
    var disk: DiskInfo
    var roots: [String]
    var total_bytes: UInt64
    var buckets: [BucketSummary]
    var plans: [PlanSummary]
    var projects: [Project]
    var items: [Item]
    var warnings: [String]
    var detected: [String]?
    var rule_hits: [String: [UInt64]]?
    /// How much more the disk holds than before (C18), when the CLI tracks it.
    var growth: Growth?
    /// Local Time Machine snapshots (C3), when the CLI reports them.
    var snapshots: Snapshots?

    var scannedAt: Date { Date(timeIntervalSince1970: TimeInterval(scanned_at)) }
    /// Some rules (e.g. git.ignored) are report-only in an ordinary bucket.
    /// Rebuild just those summaries once per report, so the sidebar and disk
    /// bar count the same items Browse shows. Elsewhere uses the original rows.
    mutating func separateReportOnlyItems(_ reportOnly: [Item]) {
        let affected = Set(reportOnly.map(\.bucket)).subtracting(buckets.filter { $0.report_only == true }.map(\.id))
        guard !affected.isEmpty else { return }
        let rows = Dictionary(grouping: items.filter { !$0.isReportOnly && affected.contains($0.bucket) }, by: \.bucket)
        for index in buckets.indices where affected.contains(buckets[index].id) {
            let visible = rows[buckets[index].id] ?? []
            buckets[index].count = visible.count
            buckets[index].bytes = visible.reduce(0) { $0 + $1.bytes }
            buckets[index].tiers = visible.reduce(into: [:]) { $0[$1.tier.rawValue, default: 0] += $1.bytes }
            buckets[index].groups = Dictionary(grouping: visible, by: \.group).map { name, items in
                GroupSummary(name: name, bytes: items.reduce(0) { $0 + $1.bytes }, count: items.count)
            }.sorted { $0.bytes > $1.bytes }
        }
    }

    var visibleBuckets: [BucketSummary] { buckets.filter { !$0.hidden && $0.report_only != true && $0.count > 0 } }
    /// Bytes nothing is using right now (junk, cold and idle) across visible buckets.
    var notInUseBytes: UInt64 { visibleBuckets.reduce(0) { $0 + $1.notInUseBytes } }
    func bytes(for status: ItemStatus) -> UInt64 { visibleBuckets.reduce(0) { $0 + $1.bytes(for: status) } }
    func plan(_ id: String) -> PlanSummary? { plans.first { $0.id == id } }
}

struct Growth: Codable, Hashable {
    /// Change in used bytes over the last day and week (negative after cleanups).
    var day_bytes: Int64?
    var week_bytes: Int64?
}

struct Snapshots: Codable, Hashable {
    var count: Int
    var bytes: UInt64?
    var names: [String]?
}

struct ScanProgress: Codable {
    var phase: String
    var detail: String
    var files: UInt64
    var bytes: UInt64
    var items: Int
    var elapsed_ms: UInt64
}

struct CleanItemResult: Codable, Identifiable {
    var id: String
    var path: String
    var name: String
    var status: String
    var bytes: UInt64
    var reason: String?
    var warnings: [String]?
    var notes: [String]?
}

struct CleanResult: Codable {
    var dry_run: Bool
    var freed_bytes: UInt64
    /// The part of `freed_bytes` sure to come back. Older CLIs omit it.
    var frees: UInt64?
    var cleaned: Int
    var skipped: Int
    var failed: Int
    var disk_free_after: UInt64
    var results: [CleanItemResult]
    var snapshot_note: String?
    var cancelled: Bool?
    var disk_free_before: UInt64?
    /// Of `freed_bytes`, what poo's background reaper is still erasing; `disk_free_after`
    /// doesn't include it yet. Absent from older CLIs.
    var erasing_bytes: UInt64?
    var erasing_frees: UInt64?
}

struct HistoryEntry: Codable {
    var at: Int64
    var bytes: UInt64
    /// The part of `bytes` sure to have come back. Older lines omit it.
    var frees: UInt64?
}

struct HistoryList: Codable {
    var history: [HistoryEntry]
}

/// One `clean-progress` line from `poo clean --progress`.
struct CleanProgressEvent: Codable {
    var done: Int
    var total: Int
    var freed_bytes: UInt64
    var total_bytes: UInt64?
    var current: String?
    var status: String?
}

struct PlanResult: Codable {
    var plan: String
    var name: String
    var description: String
    var bytes: UInt64
    var count: Int
    var target_bytes: UInt64?
    var items: [Item]

    var displayName: String { localizedCoreText(name) }
    var displayDescription: String { localizedCoreText(description) }
}

struct CatalogBucket: Codable, Identifiable, Hashable {
    var id: String
    var name: String
    var order: Int
    var color: String
    var symbol: String
    var description: String
    var hidden: Bool
    var source: String

    var displayName: String { localizedCoreText(name) }
}

struct CatalogRule: Codable, Identifiable, Hashable {
    var id: String
    var name: String
    var bucket: String
    var group: String
    var kind: String
    var enabled: Bool
    var cost: String
    var tier: Tier?
    var warm_days: Int
    var description: String
    var recommend: String?
    var source: String
    var tags: [String]?
    var stacks: [String]?
}

struct CatalogMod: Codable, Identifiable, Hashable {
    var id: String
    var name: String
    var version: String
    var description: String
    var builtin: Bool
    var enabled: Bool
    var path: String?
    var rules: Int
}

struct Catalog: Codable {
    var mods: [CatalogMod]
    var buckets: [CatalogBucket]
    var rules: [CatalogRule]
    var errors: [String]
    /// Whether the CLI can read folders macOS guards (Mail, Safari, app containers).
    var full_disk_access: Bool?
}

/// An agent `poo ask` can open with a brief (`poo ask --list`).
struct Launcher: Codable, Identifiable, Hashable {
    var id: String
    var name: String
    var kind: String?
    var available: Bool
}

struct LauncherList: Codable {
    var launchers: [Launcher]
    var `default`: String?
    var skill_installed: Bool?
}

/// `poo prompt <target>`: a brief an agent can start from.
struct AgentPrompt: Codable {
    var title: String?
    var prompt: String
    var cwd: String?
}

struct ScheduleSpec: Codable, Hashable {
    var id: String
    var plan: String
    var every: String
    var at: String?
    var when_free_below: String?
    var target_free: String?
    var max_bytes: String?
    var enabled: Bool
    var notify: Bool?
}

struct ScheduleRun: Codable, Hashable {
    var at: Int64
    var status: String
    var freed_bytes: UInt64
    var frees: UInt64?
    var cleaned: Int
    var skipped: Int
    var message: String?
}

struct ScheduleEntry: Codable, Identifiable, Hashable {
    var schedule: ScheduleSpec
    var last_run: ScheduleRun?
    var next_run: Int64?
    var id: String { schedule.id }
}

struct ScheduleList: Codable {
    var schedules: [ScheduleEntry]
    var agent_loaded: Bool?
    var agent_needs_attention: Bool?

    var needsAttention: Bool {
        schedules.contains { $0.schedule.enabled } && (agent_needs_attention ?? (agent_loaded == false))
    }
}

struct SchedulePreset: Codable, Identifiable, Hashable {
    var id: String
    var description: String
}

struct PresetList: Codable {
    var presets: [SchedulePreset]
}

struct IntegrationTarget: Codable, Identifiable, Hashable {
    var id: String
    var name: String
    var detected: Bool
    var skill_installed: Bool
    var skill_current: Bool
    var mcp_registered: Bool
    var skill_external: Bool?
    var skill_path: String?
    var mcp_config: String?

    var supportsSkill: Bool { skill_path != nil || skill_installed }
    var supportsMCP: Bool { mcp_config != nil || mcp_registered }
    var fullyInstalled: Bool {
        (supportsSkill || supportsMCP) && (!supportsSkill || skill_current) && (!supportsMCP || mcp_registered)
    }
    var installMCPOnly: Bool { supportsMCP && (skill_external == true || (skill_current && !mcp_registered)) }
}

struct IntegrationStatus: Codable {
    var targets: [IntegrationTarget]
}

struct RootsInfo: Codable {
    var roots: [String]
    var detected: Bool
}

struct Backup: Codable, Identifiable, Hashable {
    var id: String
    var at: Int64
    var kind: String
    var label: String?
    var source: String?
    var item: String?
    var path: String?
    var repo: String?
    var ref: String?
    var files: UInt64?
    var bytes: UInt64?
    var exists: Bool?

    var date: Date { Date(timeIntervalSince1970: TimeInterval(at)) }
    var title: String { label ?? source.map { URL(fileURLWithPath: $0).lastPathComponent } ?? id }

    var symbol: String {
        switch kind {
        case "files": return "doc.on.doc"
        case "stash": return "tray.and.arrow.down"
        case "branch": return "arrow.triangle.branch"
        default: return "archivebox"
        }
    }

    var kindLabel: String {
        switch kind {
        case "files": return String(localized: "Config files")
        case "stash": return String(localized: "Stash")
        case "branch": return String(localized: "Branch")
        default: return kind.capitalized
        }
    }
}

struct BackupList: Codable {
    var backups: [Backup]
    var total_bytes: UInt64?
    var dir: String?
    var budget_bytes: UInt64?
    var auto_prune_days: Int?
}

/// `[backup]` in config.toml. Defaults mirror the CLI's.
struct BackupConfig: Codable, Equatable {
    var config_files: Bool? = true
    var ignored_data: Bool? = false
    var max_file_bytes: UInt64? = 1_000_000
    var max_total_bytes: UInt64? = 50_000_000
    var max_backup_bytes: UInt64? = 2_000_000_000
    var stash_dirty: Bool? = true
    var rescue_branches: Bool? = true
    var use_trash: Bool? = false
    var auto_prune_days: Int? = 90
    var auto_prune_git: Bool? = false
}

/// `[safety]` in config.toml: what is safe to delete, and how far poo goes on its own.
struct SafetyConfig: Codable, Equatable {
    var auto_max_tier: String? = "idle"
    var keep: [String]? = []
    var check_first: [String]? = []
    var disposable: [String]? = []

    func entries(_ list: SafetyList) -> [String] {
        switch list {
        case .keep: return keep ?? []
        case .checkFirst: return check_first ?? []
        case .disposable: return disposable ?? []
        }
    }

    /// The list an exact entry is in, if any.
    func list(for entry: String) -> SafetyList? {
        SafetyList.allCases.first { entries($0).contains(entry) }
    }
}

/// The three `[safety]` lists. Entries are folders, globs, bucket:, rule: or tag:.
enum SafetyList: String, CaseIterable, Identifiable {
    case keep, checkFirst, disposable
    var id: String { rawValue }

    var key: String {
        switch self {
        case .keep: return "safety.keep"
        case .checkFirst: return "safety.check_first"
        case .disposable: return "safety.disposable"
        }
    }

    var title: String {
        switch self {
        case .keep: return String(localized: "Always keep")
        case .checkFirst: return String(localized: "Check first")
        case .disposable: return String(localized: "Disposable")
        }
    }

    var menuTitle: String {
        switch self {
        case .keep: return String(localized: "Always Keep")
        case .checkFirst: return String(localized: "Check First")
        case .disposable: return String(localized: "Disposable")
        }
    }

    var symbol: String {
        switch self {
        case .keep: return "lock.fill"
        case .checkFirst: return "eye"
        case .disposable: return "leaf"
        }
    }

    var detail: String {
        switch self {
        case .keep: return String(localized: "Never cleaned, not even when you include items in use.")
        case .checkFirst: return String(localized: "Cleaned only when you pick it. Schedules, the low-disk guard and agents leave it alone.")
        case .disposable: return String(localized: "Unused as soon as nothing is using it, without waiting for days. Data and kept items stay safe.")
        }
    }
}

/// The `[scan]` windows that decide when something is active, in use, idle or unused.
struct ScanWindows: Codable, Equatable {
    var pace: String? = "default"
    var hot_minutes: Int? = 60
    var warm_days: Int? = 7
    var idle_days: Int? = 3
    var keep_recent_checkouts: Int? = 2
    var idle_hours: Int? = 6
    var landed_idle_hours: Int? = 1
    var worktree_idle_hours: Int? = 4
}

/// What Poo.app keeps in config.toml besides `[menubar]`: `[app]`, `[updates]`, `menubar.show`.
struct AppPrefs: Codable, Equatable {
    struct App: Codable, Equatable {
        var open_at_login: Bool?
        var overview_items: String?
        var overview_area_style: String?
        var notify_cleans: Bool?
        var text_size: String?
    }
    struct Updates: Codable, Equatable {
        var check: Bool?
        var auto: Bool?
    }
    struct Menubar: Codable, Equatable {
        var show: Bool?
    }
    var app: App?
    var updates: Updates?
    var menubar: Menubar?
}

struct HookTarget: Codable, Identifiable, Hashable {
    var id: String
    var name: String
    var detected: Bool?
    var installed: Bool?
    var file: String?
}

struct HookStatus: Codable {
    var targets: [HookTarget]
    var on_agent_done: String?
    var remove_landed_worktrees: Bool?
}

// MARK: - Formatting

enum Fmt {
    private static let byteFormatter: ByteCountFormatter = {
        let f = ByteCountFormatter()
        f.countStyle = .file
        f.allowsNonnumericFormatting = false
        return f
    }()

    static func bytes(_ n: UInt64) -> String {
        n == 0 ? "0 KB" : byteFormatter.string(fromByteCount: Int64(clamping: n))
    }

    /// `frees` when it reads differently from the `size` it is part of.
    static func lower(_ frees: UInt64?, than size: UInt64) -> UInt64? {
        frees.flatMap { bytes($0) == bytes(size) ? nil : $0 }
    }

    /// A total before a clean, with what is sure to come back when clones make that less.
    static func planSize(_ size: UInt64, frees: UInt64?) -> String {
        guard let frees = lower(frees, than: size) else { return bytes(size) }
        return String(localized: "\(bytes(size)) · frees at least \(bytes(frees))")
    }

    /// What a clean (or a dry run) reports, on the same terms as `planSize`.
    static func freed(_ size: UInt64, frees: UInt64?, dryRun: Bool = false) -> String {
        guard let frees = lower(frees, than: size) else {
            return dryRun ? String(localized: "Would free \(bytes(size))") : String(localized: "Freed \(bytes(size))")
        }
        return dryRun ? String(localized: "Would free at least \(bytes(frees)) of \(bytes(size))")
            : String(localized: "Freed at least \(bytes(frees)) of \(bytes(size))")
    }

    /// Made once: list rows call `ago` for every row on every render.
    private static let relativeFormatter: RelativeDateTimeFormatter = {
        let f = RelativeDateTimeFormatter()
        f.unitsStyle = .abbreviated
        return f
    }()

    /// English "3 days ago", for agent prompts.
    static func agoEnglish(_ date: Date?) -> String {
        guard let date else { return "unknown" }
        let f = RelativeDateTimeFormatter()
        f.locale = Locale(identifier: "en_US_POSIX")
        return f.localizedString(for: date, relativeTo: Date())
    }

    static func ago(_ date: Date?) -> String {
        guard let date else { return "–" }
        return relativeFormatter.localizedString(for: date, relativeTo: Date())
    }

    private static let home = NSHomeDirectory()

    static func tilde(_ path: String) -> String {
        path.hasPrefix(home) ? "~" + path.dropFirst(home.count) : path
    }

    /// "1 item", "3 items". Plural forms live in the string catalog.
    static func items(_ n: Int) -> String { String(localized: "\(n) items") }
    static func projects(_ n: Int) -> String { String(localized: "\(n) projects") }
    static func checkouts(_ n: Int) -> String { String(localized: "\(n) checkouts") }
    static func worktrees(_ n: Int) -> String { String(localized: "\(n) worktrees") }
}

extension Color {
    init(hex: String) {
        var s = hex.trimmingCharacters(in: .whitespaces)
        if s.hasPrefix("#") { s.removeFirst() }
        var v: UInt64 = 0
        Scanner(string: s).scanHexInt64(&v)
        self.init(
            .sRGB,
            red: Double((v >> 16) & 0xFF) / 255,
            green: Double((v >> 8) & 0xFF) / 255,
            blue: Double(v & 0xFF) / 255
        )
    }
}
