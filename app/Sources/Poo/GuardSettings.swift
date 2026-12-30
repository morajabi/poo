import SwiftUI

/// The low-disk guard's numbers, as `poo schedule set guard` takes them ("5G", "10%", "1h").
/// The CLI decides what applies; this picks what to offer and keeps the numbers in order.
enum GuardSettings {
    enum Key: String, CaseIterable {
        case when_free_below, target_free, clean_in_use_when_free_below, clean_in_use_until_free, wait_if_nothing_to_clean, notify_min_freed
    }

    struct Change: Equatable {
        let key: Key
        let value: String
    }

    static let never = "never"

    /// What the guard goes by: the value set, else what the CLI says applies, else the preset's.
    static func value(_ key: Key, _ e: ScheduleEntry?) -> String {
        let s = e?.schedule
        let set: String? = switch key {
        case .when_free_below: s?.when_free_below
        case .target_free: s?.target_free
        case .clean_in_use_when_free_below, .clean_in_use_until_free: e?.effective?[key.rawValue] ?? (key == .clean_in_use_when_free_below ? s?.clean_in_use_when_free_below : s?.clean_in_use_until_free)
        case .wait_if_nothing_to_clean: s?.wait_if_nothing_to_clean
        case .notify_min_freed: s?.notify_min_freed
        }
        let preset: [Key: String] = [.when_free_below: "5G", .target_free: "20G", .clean_in_use_when_free_below: "5G", .clean_in_use_until_free: "10G", .wait_if_nothing_to_clean: "1h", .notify_min_freed: "100M"]
        return set ?? e?.effective?[key.rawValue] ?? preset[key] ?? ""
    }

    static func bytes(_ v: String, total: UInt64) -> UInt64 {
        LowDiskGuard.parseThreshold(v, total: total) ?? 0
    }

    /// Choices that make sense next to the other numbers, always with the current one.
    static func options(_ key: Key, _ e: ScheduleEntry?, total: UInt64) -> [String] {
        let size = { (k: Key) in bytes(value(k, e), total: total) }
        let all: [String] = switch key {
        case .when_free_below: ["5G", "10G", "20G", "30G", "50G"]
        case .target_free: ["10G", "20G", "30G", "50G", "100G", "200G"].filter { bytes($0, total: total) >= size(.when_free_below) }
        case .clean_in_use_when_free_below: ["1G", "2G", "5G", "10G", "20G", "30G"].filter { bytes($0, total: total) <= size(.when_free_below) }
        case .clean_in_use_until_free: ["2G", "5G", "10G", "15G", "20G", "30G", "50G", "100G"].filter {
            (size(.clean_in_use_when_free_below)...max(size(.clean_in_use_when_free_below), size(.target_free))).contains(bytes($0, total: total))
        }
        case .wait_if_nothing_to_clean: ["15m", "1h", "3h", "12h", "1d"]
        case .notify_min_freed: ["0", "100M", "500M", "1G", "5G"]
        }
        let now = value(key, e)
        if key == .wait_if_nothing_to_clean { return all.contains(now) ? all : all + [now] }
        let sizes = Set(all + (now == never ? [] : [now])).sorted { bytes($0, total: total) < bytes($1, total: total) }
        return key == .clean_in_use_when_free_below ? [never] + sizes : sizes
    }

    /// A change, and what has to move with it: the CLI refuses a target below the trigger, or
    /// a stop below the start.
    static func changes(_ key: Key, to new: String, _ e: ScheduleEntry?, total: UInt64) -> [Change] {
        var out = [Change(key: key, value: new)]
        let size = bytes(new, total: total)
        if key == .when_free_below, bytes(value(.target_free, e), total: total) <= size {
            let next = ["20G", "30G", "50G", "100G", "200G"].first { bytes($0, total: total) > size }
            out.append(Change(key: .target_free, value: next ?? new))
        }
        // Not set, it is twice the start.
        if key == .clean_in_use_when_free_below, new != never, let until = e?.schedule.clean_in_use_until_free, bytes(until, total: total) <= size {
            out.append(Change(key: .clean_in_use_until_free, value: "default"))
        }
        return out
    }

    static func applying(_ changes: [Change], to s: ScheduleSpec) -> ScheduleSpec {
        var s = s
        for c in changes {
            let v = c.value == "default" ? nil : c.value
            switch c.key {
            case .when_free_below: s.when_free_below = v
            case .target_free: s.target_free = v
            case .clean_in_use_when_free_below: s.clean_in_use_when_free_below = v
            case .clean_in_use_until_free: s.clean_in_use_until_free = v
            case .wait_if_nothing_to_clean: s.wait_if_nothing_to_clean = v
            case .notify_min_freed: s.notify_min_freed = v
            }
        }
        return s
    }

    /// "5G" as "5 GB"; a percentage stays as it is.
    static func label(_ v: String) -> String {
        guard let unit = v.last, "KMGT".contains(unit), Double(v.dropLast()) != nil else { return v }
        return "\(v.dropLast()) \(unit)B"
    }

    /// "15m" as "15 minutes", in the app's language.
    static func duration(_ v: String) -> String {
        let units: [Character: Int] = ["m": 60, "h": 3600, "d": 86_400]
        guard let u = v.last.flatMap({ units[$0] }), let n = Int(v.dropLast()) else { return v }
        return Duration.seconds(n * u).formatted(.units(allowed: [.days, .hours, .minutes], width: .wide))
    }
}

struct GuardSection: View {
    @Environment(Store.self) private var store
    @State private var more = false

    private var entry: ScheduleEntry? { store.schedules.first { $0.id == "guard" } }
    private var total: UInt64 { store.report?.disk.total ?? 1_000_000_000_000 }
    private func now(_ key: GuardSettings.Key) -> String { GuardSettings.value(key, entry) }

    var body: some View {
        Section {
            Toggle(isOn: Binding(get: { entry?.schedule.enabled ?? false }, set: { on in
                Task { await store.configure(["schedule", entry == nil ? "add" : on ? "enable" : "disable", "guard"]) }
            })) {
                Text("Clean up when the disk runs low")
            }
            Group {
                row(.when_free_below, "When free space is below") { Text(GuardSettings.label($0)) }
                row(.target_free, "Free up until") { Text(GuardSettings.label($0)) }
                row(.clean_in_use_when_free_below, "Also clean things in use", "Only if cleaning what nothing uses is not enough. They come back with the next build or download.") {
                    $0 == GuardSettings.never ? Text("Never") : Text("Below \(GuardSettings.label($0)) free")
                }
                if now(.clean_in_use_when_free_below) != GuardSettings.never {
                    row(.clean_in_use_until_free, "Stop cleaning things in use at") { Text("\(GuardSettings.label($0)) free") }
                }
                DisclosureGroup("More options", isExpanded: $more) {
                    row(.wait_if_nothing_to_clean, "With nothing left to clean, look again after", "Sooner if space keeps dropping.") { Text(GuardSettings.duration($0)) }
                    row(.notify_min_freed, "Notify me when it frees at least", "It always tells you when it cleaned things in use.") {
                        $0 == "0" ? Text("Any amount") : Text(GuardSettings.label($0))
                    }
                }
            }
            .disabled(entry?.schedule.enabled != true)
            if let l = entry?.last_run {
                Text("Last ran \(Fmt.ago(Date(timeIntervalSince1970: TimeInterval(l.at)))), \(l.status == "ran" ? String(localized: "freed \(Fmt.bytes(l.freed_bytes))") : l.status)")
                    .textStyle(.caption).foregroundStyle(.secondary)
            }
        } header: {
            Text("Low-disk guard")
        } footer: {
            Text("Cleans what nothing is using, oldest and cheapest first. Never removes big downloads like simulator runtimes or models; those wait for you. Checks every minute while Poo runs. Your agent can set these too, or use `poo schedule set guard` in Terminal.")
                .textStyle(.caption).foregroundStyle(.secondary)
        }
    }

    private func row(_ key: GuardSettings.Key, _ title: LocalizedStringKey, _ detail: LocalizedStringKey? = nil, _ text: @escaping (String) -> Text) -> some View {
        Picker(selection: Binding(get: { now(key) }, set: { new in
            Task { await store.setGuard(GuardSettings.changes(key, to: new, entry, total: total)) }
        })) {
            ForEach(GuardSettings.options(key, entry, total: total), id: \.self) { text($0).tag($0) }
        } label: {
            VStack(alignment: .leading, spacing: 2) {
                Text(title)
                if let detail { Text(detail).textStyle(.caption).foregroundStyle(.secondary) }
            }
        }
    }
}
