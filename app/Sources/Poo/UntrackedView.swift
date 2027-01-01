import SwiftUI

/// What `poo suggest --untracked` found: the biggest folders in the space Poo doesn't track,
/// and where the rest of that space is.
struct Untracked: Codable, Equatable {
    struct Folder: Codable, Equatable, Identifiable {
        var path: String
        var bytes: UInt64
        /// Only the smaller things in it: its big folders are listed on their own.
        var partial: Bool?
        var largest: [Child]?
        /// The report-only item that covers it, already listed under Elsewhere.
        var item: String?
        var id: String { path }
    }

    struct Child: Codable, Equatable {
        var name: String
        var bytes: UInt64
    }

    struct Volume: Codable, Equatable {
        var name: String
        var bytes: UInt64
    }

    var min_bytes: UInt64
    var folders: [Folder]
    var smaller_bytes: UInt64
    var volumes: [Volume]
    /// 0 when the CLI can't tell.
    var unseen_bytes: UInt64
    /// The parts add up to more than "Other files": copies on the disk share space.
    var overlaps: Bool?
    var unreadable: [String]

    /// The command's answer: `{"untracked": {...}}`.
    struct Answer: Codable { var untracked: Untracked }

    /// Folders to list: the ones no row above explains, biggest first.
    var shown: [Folder] { Array(folders.filter { $0.item == nil }.prefix(30)) }
    var hiddenBytes: UInt64 { folders.filter { $0.item == nil }.dropFirst(30).reduce(0) { $0 + $1.bytes } }
    var volumeBytes: UInt64 { volumes.reduce(0) { $0 + $1.bytes } }
}

/// "Other files" in Elsewhere: reading every folder takes a while, so it runs when asked.
struct UntrackedSection: View {
    @Environment(Store.self) private var store
    /// The size of "Other files" in the disk bar.
    var bytes: UInt64

    var body: some View {
        Section("Other files") {
            HStack(spacing: 10) {
                Image(systemName: "questionmark.folder").foregroundStyle(.secondary).frame(width: 20)
                VStack(alignment: .leading, spacing: 1) {
                    Text("Space Poo doesn't track")
                    Text(status).textStyle(.caption).foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
                Spacer(minLength: 8)
                Text(Fmt.bytes(bytes)).monospacedDigit().foregroundStyle(.secondary)
                if store.findingUntracked {
                    ProgressView().controlSize(.small)
                } else {
                    Button(store.untracked == nil ? "Find Biggest Folders" : "Look Again") {
                        Task { await store.findUntracked() }
                    }
                    .scaledControlSize(.small)
                }
            }
            .padding(.vertical, 2)
            if let u = store.untracked {
                ForEach(u.shown) { f in
                    ElsewhereRow(symbol: "folder", title: title(f), detail: Fmt.tilde(f.path), bytes: f.bytes, path: f.path,
                                 tip: inside(f), tipLabel: String(localized: "Inside"))
                }
                if u.hiddenBytes + u.smaller_bytes > 0 {
                    ElsewhereRow(symbol: "square.grid.3x3", title: String(localized: "Smaller folders"),
                                 detail: String(localized: "Everything else Poo could read"), bytes: u.hiddenBytes + u.smaller_bytes)
                }
                if u.volumeBytes > 0 {
                    ElsewhereRow(symbol: "internaldrive", title: String(localized: "macOS and swap"),
                                 detail: u.volumes.filter { $0.bytes >= 100_000_000 }.map { "\($0.name) \(Fmt.bytes($0.bytes))" }.joined(separator: ", "),
                                 bytes: u.volumeBytes)
                }
                if u.unseen_bytes > 0 || !u.unreadable.isEmpty {
                    ElsewhereRow(symbol: "eye.slash", title: String(localized: "Not visible to Poo"),
                                 detail: String(localized: "Folders it may not read, local snapshots and file system data"),
                                 bytes: u.unseen_bytes > 0 ? u.unseen_bytes : nil,
                                 tip: u.unreadable.isEmpty ? nil : u.unreadable.prefix(20).map(Fmt.tilde).joined(separator: "\n"),
                                 tipLabel: String(localized: "Details"))
                }
                if u.overlaps == true {
                    Text("Copies on this disk share space, so these can add up to more than the total.")
                        .textStyle(.caption).foregroundStyle(.secondary)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
        }
    }

    private var status: String {
        if store.findingUntracked { return String(localized: "Reading your folders. This can take a few minutes.") }
        if let e = store.untrackedError { return e }
        return String(localized: "Apps, documents, macOS. Poo only shows what's there and never cleans it.")
    }

    private func title(_ f: Untracked.Folder) -> String {
        let name = (f.path as NSString).lastPathComponent
        return f.partial == true ? String(localized: "Smaller things in \(name)") : name
    }

    private func inside(_ f: Untracked.Folder) -> String? {
        let l = f.largest ?? []
        return l.isEmpty ? nil : l.map { "\($0.name) · \(Fmt.bytes($0.bytes))" }.joined(separator: "\n")
    }
}
