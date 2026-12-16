import CoreGraphics
import Foundation
import Testing

@testable import FreefallClient
import FreefallCore

/// F11 and F12 with stubbed Accessibility: whole-screen focus is asked of the
/// focused application (with the short timeout set first), and a web page's
/// focus is found through the page's own focus or its caret. Web pages fail
/// closed: an empty page, a failed read, or a page no complete scan walked
/// holds the frame.
@Suite struct SecureFieldWebFocusTests {
    typealias Read<T> = SecureFieldMask.AXRead<T>

    /// A fake AX tree: element ids with their answers, and a log of every read.
    final class Tree: @unchecked Sendable {
        var role: [Int: Read<String>] = [:]
        var subrole: [Int: Read<String>] = [:]
        var frame: [Int: Read<CGRect>] = [:]
        var focused: [Int: Read<Int>] = [:]
        var caret: [Int: Read<Int>] = [:]
        var parent: [Int: Read<Int>] = [:]
        var children: [Int: Read<Int>] = [:]  // unset: one child
        var kids: [Int: Read<[Int]>] = [:]  // the page walk; unset: none
        var search: [Int: Read<[Int]>] = [:]  // unset: not supported
        var focusedApp: Read<Int> = .value(1)
        var log: [String] = []
        var clock = 0.0
        var tick = 0.0  // added to the clock on each read of it

        var ops: SecureFieldMask.AXOps<Int> {
            SecureFieldMask.AXOps<Int>(
                focusedApp: { self.log.append("focusedApp"); return self.focusedApp },
                app: { pid in self.log.append("app \(pid)"); return Int(pid) },
                setTimeout: { self.log.append("timeout \($0)") },
                focused: { self.log.append("focused \($0)"); return self.focused[$0] ?? .absent },
                role: { self.role[$0] ?? .absent },
                subrole: { self.subrole[$0] ?? .absent },
                frame: { self.frame[$0] ?? .absent },
                caret: { self.log.append("caret \($0)"); return self.caret[$0] ?? .absent },
                parent: { self.parent[$0] ?? .absent },
                childCount: { self.children[$0] ?? .value(1) },
                same: { $0 == $1 },
                identity: { $0 },
                onPage: { self.log.append("page \($0)") },
                emptyPage: { self.log.append("emptyPage \($0)") },
                children: { self.log.append("children \($0)"); return self.kids[$0] ?? .value([]) },
                search: { self.log.append("search \($0)"); return self.search[$0] ?? .absent },
                now: { self.clock += self.tick; return self.clock })
        }

        func field(_ id: Int, secure: Bool, at f: CGRect = CGRect(x: 5, y: 6, width: 70, height: 20)) {
            role[id] = .value("AXTextField")
            subrole[id] = .value(secure ? "AXSecureTextField" : "")
            frame[id] = .value(f)
        }
    }

    static let box = CGRect(x: 5, y: 6, width: 70, height: 20)

    // MARK: F11

    @Test func wholeScreenAsksTheFocusedAppWithTheTimeoutSetFirst() {
        let t = Tree()
        t.focused[1] = .value(10)
        t.field(10, secure: true)
        #expect(SecureFieldMask.focusedField(.screen(front: nil), t.ops) == .secure(Self.box))
        #expect(Array(t.log.prefix(4)) == ["focusedApp", "timeout 1", "focused 1", "timeout 10"])
    }

    @Test func privateModeAsksTheSharedAppWithTheTimeoutSetFirst() {
        let t = Tree()
        t.focused[42] = .value(10)
        t.field(10, secure: true)
        #expect(SecureFieldMask.focusedField(.app(42), t.ops) == .secure(Self.box))
        #expect(Array(t.log.prefix(4)) == ["app 42", "timeout 42", "focused 42", "timeout 10"])
        #expect(!t.log.contains("focusedApp"))
    }

    @Test func eachFocusedAppAnswerIsClassified() {
        let cases: [(Read<Int>, SecureFieldMask.FocusedField)] = [
            (.absent, .none), (.failed(.cannotComplete), .unknown), (.failed(.apiDisabled), .noAccess),
        ]
        for (answer, want) in cases {
            let t = Tree()
            t.focusedApp = answer
            #expect(SecureFieldMask.focusedField(.screen(front: 42), t.ops) == want)
            #expect(t.log == ["focusedApp"])  // nothing else is asked
        }
    }

    // MARK: F12

    func page() -> Tree {
        let t = Tree()
        t.focused[42] = .value(2)
        t.role[2] = .value("AXWebArea")
        return t
    }

    @Test func aPagesOwnFocusIsThePasswordField() {
        let t = page()
        t.focused[2] = .value(10)
        t.field(10, secure: true)
        #expect(SecureFieldMask.focusedField(.app(42), t.ops) == .secure(Self.box))
        #expect(!t.log.contains("caret 2"))  // its focus answered
    }

    @Test func theCaretFindsThePasswordFieldWhenThePageSaysItselfIsFocused() {
        let t = page()
        t.focused[2] = .value(2)
        t.caret[2] = .value(10)
        t.field(10, secure: true)
        #expect(SecureFieldMask.focusedField(.app(42), t.ops) == .secure(Self.box))
    }

    @Test func aCaretInsideAPasswordFieldCountsAsTheField() {
        let t = page()
        t.focused[2] = .absent
        t.caret[2] = .value(11)
        t.role[11] = .value("AXStaticText")
        t.parent[11] = .value(12)
        t.role[12] = .value("AXGroup")
        t.parent[12] = .value(10)
        t.field(10, secure: true)
        #expect(SecureFieldMask.focusedField(.app(42), t.ops) == .secure(Self.box))
    }

    @Test func aCaretInAnOrdinaryFieldIsNotMasked() {
        let t = page()
        t.caret[2] = .value(11)
        t.role[11] = .value("AXStaticText")
        t.parent[11] = .value(10)
        t.field(10, secure: false)
        t.parent[10] = .value(2)  // the walk stops at the page
        #expect(SecureFieldMask.focusedField(.app(42), t.ops) == .none)
    }

    @Test func aFramesPageIsAskedInTurn() {
        let t = page()
        t.focused[2] = .value(3)
        t.role[3] = .value("AXWebArea")
        t.focused[3] = .value(10)
        t.field(10, secure: true)
        #expect(SecureFieldMask.focusedField(.app(42), t.ops) == .secure(Self.box))
    }

    @Test func aPageThatAnswersButNeverSaysWhereIsReportedWithItsIdentity() {
        for (focus, caret) in [(Read<Int>.absent, Read<Int>.absent), (.value(2), .absent), (.absent, .value(2))] {
            let t = page()
            t.focused[2] = focus
            t.caret[2] = caret
            #expect(SecureFieldMask.focusedField(.app(42), t.ops) == .webArea(page: 2))
            #expect(t.log.contains("page 2") && !t.log.contains { $0.hasPrefix("emptyPage") })
        }
        // In a frame: the innermost page that answered.
        let t = page()
        t.focused[2] = .value(3)
        t.role[3] = .value("AXWebArea")
        #expect(SecureFieldMask.focusedField(.app(42), t.ops) == .webArea(page: 3))
    }

    /// N2: any read on the web path that fails (not merely absent) cannot
    /// tell, so the frame is held.
    @Test func anyFailedReadOnTheWebPathIsUnknown() {
        let failures: [(String, (Tree) -> Void)] = [
            ("page focus", { $0.focused[2] = .failed(.cannotComplete) }),
            ("caret", { $0.caret[2] = .failed(.cannotComplete) }),
            ("caret type", { $0.caret[2] = .failed(.illegalArgument) }),
            ("children", { $0.children[2] = .failed(.cannotComplete) }),
            ("focused element's role", { t in t.focused[2] = .value(10); t.role[10] = .failed(.cannotComplete) }),
            ("caret element's parent", { t in t.caret[2] = .value(11); t.role[11] = .value("AXStaticText")
                t.parent[11] = .failed(.cannotComplete) }),
            ("parent's subrole", { t in t.caret[2] = .value(11); t.role[11] = .value("AXStaticText")
                t.parent[11] = .value(12); t.role[12] = .value("AXGroup"); t.subrole[12] = .failed(.cannotComplete) }),
        ]
        for (what, broken) in failures {
            let t = page()
            broken(t)
            #expect(SecureFieldMask.focusedField(.app(42), t.ops) == .unknown, "\(what)")
        }
        let t = page()
        t.focused[2] = .failed(.apiDisabled)
        #expect(SecureFieldMask.focusedField(.app(42), t.ops) == .noAccess)
    }

    /// A page with no children: its web content is not exposed (the
    /// browser's tree is off) or not built yet. Held, never sent unmasked.
    @Test func aPageThatShowsNoContentIsHeldAsHidden() {
        for empty in [Read<Int>.value(0), .absent] {
            let t = page()
            t.children[2] = empty
            #expect(SecureFieldMask.focusedField(.app(42), t.ops) == .hiddenPage)
            #expect(!t.log.contains("focused 2"))  // nothing more is asked of it
            #expect(t.log.contains("emptyPage 42"))  // S3: its app is asked for its tree
        }
        // The same inside a frame.
        let t = page()
        t.focused[2] = .value(3)
        t.role[3] = .value("AXWebArea")
        t.children[3] = .value(0)
        #expect(SecureFieldMask.focusedField(.app(42), t.ops) == .hiddenPage)
        // Its own hold, which says Freefall cannot see the page, not "click into the app".
        let (m, _) = mask()
        m.focused = { _ in .hiddenPage }
        #expect(m.verdict(.app(42)) == .hold(.webPageHidden))
        #expect(m.verdict(.screen(front: nil)) == .hold(.webPageHidden))
        let text = SecureFieldMask.Hold.webPageHidden.overlayText
        #expect(text.contains("can't see this page's content") && !text.contains("Click into"))
    }

    @Test func framesNestedPastTheLimitAreUnknown() {
        let t = page()
        for id in 2..<8 {
            t.role[id] = .value("AXWebArea")
            t.focused[id] = .value(id + 1)
        }
        #expect(SecureFieldMask.focusedField(.app(42), t.ops) == .unknown)
    }

    @Test func aNonWebFocusIsNeverAskedForACaret() {
        let t = Tree()
        t.focused[42] = .value(10)
        t.field(10, secure: false)
        #expect(SecureFieldMask.focusedField(.app(42), t.ops) == .none)
        #expect(!t.log.contains { $0.hasPrefix("caret") })
    }

    // MARK: Verdicts for a page that would not say where its focus is (S1)

    final class Clock: @unchecked Sendable {
        var t = 0.0
        var queued: [() -> Void] = []
        var result = SecureFieldMask.PageCheck.clean
        var checked: [Int] = []
    }

    func mask(page: Int = 2) -> (SecureFieldMask, Clock) {
        let m = SecureFieldMask()
        let c = Clock()
        m.now = { c.t }
        m.trusted = { true }
        m.background = { c.queued.append($0) }
        m.focused = { _ in .webArea(page: page) }
        m.scan = { _ in .init(rects: [CGRect(x: 1, y: 2, width: 30, height: 10)]) }  // another field of the app
        m.checkPage = { c.checked.append($0); return c.result }
        return (m, c)
    }

    func runAll(_ c: Clock) { while !c.queued.isEmpty { c.queued.removeFirst()() } }

    @Test func aPageFlowsOnlyOnceACheckOfThatPageFoundItClean() {
        let (m, c) = mask()
        #expect(m.verdict(.app(42)) == .hold(.webFieldUnknown))  // first frames of the page: not checked yet
        runAll(c)
        #expect(c.checked == [2])
        // Clean: sent, with the app's other password fields masked.
        #expect(m.verdict(.app(42)) == .mask([CGRect(x: 1, y: 2, width: 30, height: 10)]))
        #expect(m.verdict(.screen(front: nil)) == .mask([]))  // no app to scan, but the page is clean
    }

    @Test func aCleanPageKeepsFlowingWhileItIsCheckedAgain() {
        let (m, c) = mask()
        _ = m.verdict(.app(42))
        runAll(c)
        c.t = 0.3
        _ = m.verdict(.app(42))
        runAll(c)
        #expect(c.checked == [2])  // fresh: not checked again
        c.t = 0.6
        guard case .mask = m.verdict(.app(42)) else { Issue.record("held while re-checked"); return }
        #expect(c.checked == [2])
        runAll(c)
        #expect(c.checked == [2, 2])  // checked again in the background
        // A check older than a second no longer counts (none came back).
        let (late, lc) = mask()
        _ = late.verdict(.app(42))
        runAll(lc)
        lc.t = 0.6
        _ = late.verdict(.app(42))
        lc.queued.removeAll()  // the re-check never comes back
        lc.t = 1.1
        #expect(late.verdict(.app(42)) == .hold(.webFieldUnknown))
    }

    @Test func eachPageCheckOutcomeHolds() {
        let cases: [(SecureFieldMask.PageCheck, SecureFieldMask.Hold)] = [
            (.found, .webFieldUnknown), (.failed, .webFieldUnknown), (.capped, .webPageTooLarge),
        ]
        for (result, hold) in cases {
            let (m, c) = mask()
            c.result = result
            _ = m.verdict(.app(42))
            runAll(c)
            #expect(m.verdict(.app(42)) == .hold(hold), "\(result)")
            #expect(m.verdict(.screen(front: nil)) == .hold(hold))
        }
    }

    /// N3 and S1: another page has its own check; a page found clean says
    /// nothing about the next one.
    @Test func eachPageIsCheckedOnItsOwn() {
        var page = 2
        let (m, c) = mask()
        m.focused = { _ in .webArea(page: page) }
        _ = m.verdict(.app(42))
        runAll(c)
        guard case .mask = m.verdict(.app(42)) else { Issue.record("held"); return }
        page = 9
        #expect(m.verdict(.app(42)) == .hold(.webFieldUnknown))
        runAll(c)
        #expect(c.checked == [2, 9])
        guard case .mask = m.verdict(.app(42)) else { Issue.record("held"); return }
    }

    @Test func theHoldReasonsFitTheBrainsLimit() {
        for reason in [SecureFieldMask.Hold.webFieldUnknown, .webPageTooLarge] {
            #expect(reason.rawValue.count <= 200 && reason.rawValue.hasPrefix("frame held:"))
        }
    }

    // MARK: Checking one page (S1)

    @Test func theSearchFindsAPasswordFieldOrACleanPage() {
        let t = page()
        t.field(10, secure: false)
        t.field(11, secure: true)
        t.search[2] = .value([10, 11])
        #expect(SecureFieldMask.checkPage(2, t.ops) == .found)
        t.search[2] = .value([10])
        #expect(SecureFieldMask.checkPage(2, t.ops) == .clean)
        t.search[2] = .value([])
        #expect(SecureFieldMask.checkPage(2, t.ops) == .clean)
        #expect(!t.log.contains { $0.hasPrefix("children") })  // the search answered: no walk
    }

    @Test func aSearchThatFailsOrTimesOutNeverLetsFramesThrough() {
        let t = page()
        t.search[2] = .failed(.cannotComplete)
        #expect(SecureFieldMask.checkPage(2, t.ops) == .failed)
        #expect(!t.log.contains { $0.hasPrefix("children") })
        t.search[2] = .value([10])
        t.role[10] = .value("AXTextField")
        t.subrole[10] = .failed(.cannotComplete)
        #expect(SecureFieldMask.checkPage(2, t.ops) == .failed)
        t.search[2] = .value(Array(100..<(100 + SecureFieldMask.searchLimit)))
        #expect(SecureFieldMask.checkPage(2, t.ops) == .capped)
    }

    @Test func withoutTheSearchOnlyThatPageIsWalked() {
        let t = page()
        t.kids[2] = .value([3, 4])
        t.role[3] = .value("AXGroup")
        t.kids[3] = .value([10])
        t.field(10, secure: false)
        t.role[4] = .value("AXGroup")
        #expect(SecureFieldMask.checkPage(2, t.ops) == .clean)
        #expect(t.log.contains("search 2"))
        t.kids[4] = .value([11])
        t.field(11, secure: true)
        #expect(SecureFieldMask.checkPage(2, t.ops) == .found)
        t.kids[4] = .value([])
        t.kids[3] = .failed(.cannotComplete)  // a read that fails anywhere in the page
        #expect(SecureFieldMask.checkPage(2, t.ops) == .failed)
    }

    @Test func theWalkStopsAtItsOwnBudget() {
        let t = page()
        t.kids[2] = .value(Array(3..<50))
        for id in 3..<50 { t.role[id] = .value("AXGroup") }
        #expect(SecureFieldMask.checkPage(2, t.ops, maxNodes: 10) == .capped)
        t.tick = 0.1
        #expect(SecureFieldMask.checkPage(2, t.ops, deadline: 0.3) == .capped)
        t.tick = 0
        #expect(SecureFieldMask.checkPage(2, t.ops) == .clean)
    }

    // MARK: AXManualAccessibility for Chromium browsers (b)

    @Test(arguments: ["com.google.Chrome", "com.google.Chrome.canary", "com.microsoft.edgemac", "com.brave.Browser",
                      "company.thebrowser.Browser", "com.vivaldi.Vivaldi", "com.operasoftware.Opera",
                      "org.chromium.Chromium"])
    func chromiumBrowsersAreAskedForTheirTree(bundle: String) {
        #expect(SecureFieldMask.wantsManualAccessibility(bundleID: bundle, electron: false))
    }

    @Test func otherAppsAreAskedOnlyWhenBuiltOnElectron() {
        for bundle in ["com.apple.Safari", "org.mozilla.firefox", "com.apple.TextEdit", nil] {
            #expect(!SecureFieldMask.wantsManualAccessibility(bundleID: bundle, electron: false))
        }
        #expect(SecureFieldMask.wantsManualAccessibility(bundleID: "com.tinyspeck.slackmacgap", electron: true))
    }

    @Test func theFlagIsSetOnlyWhenOffAndOnlyThenIsOursToSetBack() {
        var sets = 0
        let set: (Int) -> Bool = { _ in sets += 1; return true }
        #expect(SecureFieldMask.turnOn(1, read: { _ in .value(true) }, set: set) == .alreadyOn)  // not ours
        #expect(sets == 0)
        for current in [Read<Bool>.value(false), .absent, .failed(.cannotComplete)] {
            #expect(SecureFieldMask.turnOn(1, read: { _ in current }, set: set) == .flipped)
        }
        #expect(sets == 3)
        #expect(SecureFieldMask.turnOn(1, read: { _ in .value(false) }, set: { _ in false }) == .failed)
    }

    /// A set that failed is asked again later, never marked as asked; an
    /// answer (turned on, or already on) is final for that process.
    @Test func aFailedSetIsAskedAgainLater() {
        var l = SecureFieldMask.ManualLedger()
        let id = ProcessIdentity(pid: 600, startSec: 1, startUsec: 0)
        #expect(l.due(id, now: 0))
        let failed = l.record(id, .failed, now: 0)
        #expect(!failed)
        #expect(!l.due(id, now: 1))  // not on every frame
        #expect(l.due(id, now: SecureFieldMask.ManualLedger.retryAfter))
        let flipped = l.record(id, .flipped, now: 2)
        #expect(flipped)  // the flipped list changed
        #expect(l.flipped == [id] && !l.due(id, now: 100))
        let other = ProcessIdentity(pid: 601, startSec: 1, startUsec: 0)
        let alreadyOn = l.record(other, .alreadyOn, now: 3)
        #expect(!alreadyOn)
        #expect(!l.due(other, now: 100) && l.flipped == [id])  // not ours to set back
        // The same pid, another process instance: asked on its own.
        #expect(l.due(ProcessIdentity(pid: 600, startSec: 9, startUsec: 0), now: 100))
    }

    // MARK: Overlay text (S2)

    @Test func eachHoldSaysWhyAndOnlyAFocusedPasswordFieldIsNamedAsOne() {
        let all: [SecureFieldMask.Hold] = [.focusedUnknown, .noBounds, .noAccess, .webFieldUnknown, .webPageTooLarge,
                                           .webPageHidden]
        #expect(Set(all.map(\.overlayText)).count == all.count)
        for hold in all {
            #expect(hold.overlayText.contains("a password field") == (hold == .noBounds), "\(hold)")
        }
        #expect(SecureFieldMask.Hold.webFieldUnknown.overlayText.contains("Click into the page"))
    }

    // MARK: The flipped list survives a crash (S5)

    @Test func theFlippedListIsSetBackAtTheNextLaunch() throws {
        let dir = FileManager.default.temporaryDirectory.appendingPathComponent("ff-manual-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: dir) }
        let file = dir.appendingPathComponent("manual-accessibility.json")
        let alive = ProcessIdentity(pid: 501, startSec: 10, startUsec: 1)
        let restarted = ProcessIdentity(pid: 502, startSec: 10, startUsec: 1)
        let gone = ProcessIdentity(pid: 503, startSec: 10, startUsec: 1)
        SecureFieldMask.saveFlipped([alive, restarted, gone], to: file)
        #expect(SecureFieldMask.loadFlipped(from: file) == [alive, restarted, gone])
        var setOff: [pid_t] = []
        SecureFieldMask.restoreAfterCrash(file: file, current: { pid in
            switch pid {
            case 501: return alive
            case 502: return ProcessIdentity(pid: 502, startSec: 99, startUsec: 0)  // another process on the pid
            default: return nil
            }
        }, setOff: { setOff.append($0) })
        #expect(setOff == [501])  // only the same process instance
        #expect(!FileManager.default.fileExists(atPath: file.path))  // forgotten once restored
        // At most the newest maxSavedRows rows are kept.
        let many = (0..<100).map { ProcessIdentity(pid: Int32(700 + $0), startSec: 1, startUsec: 0) }
        SecureFieldMask.saveFlipped(many, to: file)
        let kept = SecureFieldMask.loadFlipped(from: file)
        #expect(kept.count == SecureFieldMask.maxSavedRows && kept == Array(many.suffix(SecureFieldMask.maxSavedRows)))
        // An empty list leaves no file; a damaged file restores nothing.
        SecureFieldMask.saveFlipped([], to: file)
        #expect(!FileManager.default.fileExists(atPath: file.path))
        try Data("not json".utf8).write(to: file)
        #expect(SecureFieldMask.loadFlipped(from: file).isEmpty)
    }
}
