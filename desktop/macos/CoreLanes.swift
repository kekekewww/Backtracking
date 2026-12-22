import Foundation

/// The channel groups of a lane as the core reads them. `list` lasts as long as this object.
final class CoreGroups {
    let list: UnsafeMutablePointer<BtChannelGroup>
    let count: Int
    private let ids: [UnsafeMutablePointer<CChar>?]

    init(_ groups: [AddonChannelGroup]) {
        count = groups.count
        ids = groups.map { strdup($0.id) }
        list = UnsafeMutablePointer<BtChannelGroup>.allocate(capacity: max(1, groups.count))
        for (index, group) in groups.enumerated() {
            (list + index).initialize(to: BtChannelGroup(
                id: UnsafePointer(ids[index]), channels: UInt32(group.channels.count),
                positioned: group.positioned ? 1 : 0
            ))
        }
    }

    deinit {
        list.deallocate()
        for id in ids { free(id) }
    }

    /// The place of the group that a lane `width` channels wide shows when `asked` is wanted.
    /// Nil when none fits it. Such a lane shows every channel.
    static func onShow(_ groups: [AddonChannelGroup], asked: String?, width: Int) -> Int? {
        let known = CoreGroups(groups)
        let index: Int32 = withExtendedLifetime(known) {
            guard let asked else { return bt_group_on_show(known.list, known.count, UInt32(width), nil) }
            return asked.withCString { bt_group_on_show(known.list, known.count, UInt32(width), $0) }
        }
        return index < 0 ? nil : Int(index)
    }
}

/// What the core has to know of the lanes of a frozen capture beside their audio. What `list`
/// points to lasts as long as this object.
final class CoreLanes: @unchecked Sendable {
    let list: [BtLane]
    private let texts: [UnsafeMutablePointer<CChar>?]
    private let groups: [CoreGroups]
    private let positions: [Int: FrozenPositionsHandle]

    /// One lane for each route. The others go by its place, and a lane may be missing in them.
    init(
        routes: [UInt32], labels: [[String]] = [], groups: [[AddonChannelGroup]] = [],
        positions: [Int: FrozenPositionsHandle] = [:], names: [String] = [], shown: [String?] = [],
        hidesSilent: Set<Int> = []
    ) {
        var texts: [UnsafeMutablePointer<CChar>?] = []
        func text(_ value: String?) -> UnsafePointer<CChar>? {
            guard let value else { return nil }
            let copy = strdup(value)
            texts.append(copy)
            return UnsafePointer(copy)
        }
        let known = routes.indices.map { CoreGroups(groups.indices.contains($0) ? groups[$0] : []) }
        var list: [BtLane] = []
        for lane in routes.indices {
            let name: String? = names.indices.contains(lane) ? names[lane] : nil
            let channels: [String] = labels.indices.contains(lane) ? labels[lane] : []
            let onShow: String? = shown.indices.contains(lane) ? shown[lane] : nil
            list.append(BtLane(
                route: routes[lane],
                source_name: text(name),
                channel_labels: text(channels.isEmpty ? nil : channels.joined(separator: "\t")),
                groups: UnsafePointer(known[lane].list),
                group_count: known[lane].count,
                shown_group: text(onShow),
                hides_silent: hidesSilent.contains(lane) ? 1 : 0,
                positions: positions[lane]?.pointer
            ))
        }
        self.list = list
        self.texts = texts
        self.groups = known
        self.positions = positions
    }

    deinit {
        for text in texts { free(text) }
    }

    /// Hands `body` one lane, for drawing a row of it.
    func withLane(_ lane: Int, _ body: (UnsafePointer<BtLane>?) -> Void) {
        list.withUnsafeBufferPointer { lanes in
            guard lanes.indices.contains(lane), let first = lanes.baseAddress else { body(nil); return }
            body(first + lane)
        }
    }

    /// Hands `body` these rows of `frozen`, whose lanes these are. No rows are every lane whole.
    func withClip<Value>(
        of frozen: OpaquePointer, _ range: Range<UInt64>, rows: [RowIdentity], fades: BtFades,
        forceMono: Bool, pairBinaural: Bool, _ body: (UnsafePointer<BtClip>) -> Value
    ) -> Value {
        let chosen = rows.map(\.core)
        return list.withUnsafeBufferPointer { lanes in
            chosen.withUnsafeBufferPointer { rows in
                let clip = BtClip(
                    frozen: frozen, lanes: lanes.baseAddress, lane_count: lanes.count,
                    rows: rows.baseAddress, row_count: rows.count,
                    first: range.lowerBound, end: range.upperBound, fades: fades,
                    force_mono: forceMono ? 1 : 0, pair_binaural: pairBinaural ? 1 : 0
                )
                return withUnsafePointer(to: clip, body)
            }
        }
    }
}
