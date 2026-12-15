// Notifications: Claude recognised and grouped as "Claude Code", image URLs, stagger delays.
//   qs -p test-claude.qml   (scripts/shell-test.sh); prints PASS or FAIL
import QtQuick
import Quickshell
import qs
import qs.services

ShellRoot {
    Component.onCompleted: {
        const n = (appName, summary, desktopEntry) => ({ appName, summary, desktopEntry: desktopEntry ?? "" });
        const got = [
            Notifications.isClaude(n("", "Claude Code")),
            Notifications.isClaude(n("Claude", "Done")),
            Notifications.isClaude(n("ghostty", "x", "claude-desktop")),
            Notifications.isClaude(n("Discord", "Claude Code fans")),
            Notifications.isClaude(n("", "Screenshot")),
            Notifications.appKey(n("", "Claude Code")),
            Notifications.appKey(n("Firefox", "x")),
            Notifications.appKey(n("", "x")) === I18n.tr("Unknown"),
            // Spectacle sends a bare path as the image; Quickshell treats that as an icon name.
            Notifications.imageUrl("/home/x/Shot 1.png"),
            Notifications.imageUrl("file:///a.png"),
            Notifications.imageUrl("image://qsimage/1"),
            Notifications.imageUrl(""),
            // A delegate being removed has index -1: never a negative pause.
            Notifications.staggerDelay(-1, 40, 6),
            Notifications.staggerDelay(2, 40, 6),
            Notifications.staggerDelay(99, 40, 6)
        ];
        const expected = [true, true, true, false, false, "Claude Code", "Firefox", true,
            "file:///home/x/Shot%201.png", "file:///a.png", "image://qsimage/1", "", 0, 80, 200];
        const ok = JSON.stringify(got) === JSON.stringify(expected);
        console.log((ok ? "PASS " : "FAIL ") + JSON.stringify(got) + (ok ? "" : "\n  expected " + JSON.stringify(expected)));
        Qt.callLater(Qt.quit);
    }
}
