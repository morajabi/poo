import XCTest
@testable import Poo

final class UntrackedTests: XCTestCase {
    /// The shape `poo suggest --untracked --json` prints (src/untracked.rs).
    private func decode(_ folders: String) throws -> Untracked {
        let json = """
        {"untracked": {"used_bytes": 400, "tracked_bytes": 300, "untracked_bytes": 100, "min_bytes": 10, "smaller_bytes": 9,
         "folders": [\(folders)], "volumes": [{"name": "VM", "bytes": 14}, {"name": "Preboot", "bytes": 10}],
         "unseen_bytes": 0, "overlaps": true, "unreadable": ["/private/var/db"]}}
        """
        return try JSONDecoder().decode(Untracked.Answer.self, from: Data(json.utf8)).untracked
    }

    func testListsFoldersElsewhereDoesNotAlreadyShow() throws {
        let u = try decode("""
        {"path": "/Users/me/Movies", "bytes": 40, "largest": [{"name": "a.mov", "bytes": 30}]},
        {"path": "/Users/me/Games", "bytes": 20, "largest": [], "item": "Steam games"},
        {"path": "/Users/me/Library", "bytes": 12, "partial": true, "largest": []}
        """)
        XCTAssertEqual(u.shown.map(\.path), ["/Users/me/Movies", "/Users/me/Library"])
        XCTAssertEqual(u.shown.last?.partial, true)
        XCTAssertEqual(u.hiddenBytes, 0)
        XCTAssertEqual(u.volumeBytes, 24)
        XCTAssertEqual(u.overlaps, true)
    }

    func testALongListKeepsCountingWhatItLeavesOut() throws {
        let u = try decode((0..<33).map { "{\"path\": \"/f\($0)\", \"bytes\": 11, \"largest\": []}" }.joined(separator: ","))
        XCTAssertEqual(u.shown.count, 30)
        XCTAssertEqual(u.hiddenBytes, 33)
    }
}
