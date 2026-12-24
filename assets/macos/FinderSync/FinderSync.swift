import Cocoa
import FinderSync

/// 访达右键菜单扩展：在选中的文件或目录上提供一级菜单项「使用小米互传发送」。
/// 扩展运行在沙盒中，通过写入清单 JSON 并打开 `xiaomi-interconnect://mishare-send` 将路径交给主应用。
@objc(FinderSync)
final class FinderSync: FIFinderSync {
    private enum Config {
        static let urlScheme = "xiaomi-interconnect"
        static let urlHost = "mishare-send"
        static let manifestQueryKey = "manifest"
        static let manifestSubdir = "finder-send"
        static let manifestVersion = 1
        static let fallbackBundleID = "com.xiaomi.interconnect.finder-sync"
        static let menuTitle = "使用小米互传发送"
        static let manifestRetentionSeconds: TimeInterval = 3600
    }

    override init() {
        super.init()
        FIFinderSyncController.default().directoryURLs = [URL(fileURLWithPath: "/")]
    }

    override func menu(for menuKind: FIMenuKind) -> NSMenu? {
        guard menuKind == .contextualMenuForItems else {
            return nil
        }
        guard !selectedLocalFilePaths().isEmpty else {
            return nil
        }

        let menu = NSMenu(title: "")
        let item = NSMenuItem(
            title: Config.menuTitle,
            action: #selector(sendSelection(_:)),
            keyEquivalent: ""
        )
        item.target = self
        item.image = Self.menuIcon()
        menu.addItem(item)
        return menu
    }

    /// 收集当前选中的本地文件路径（无选中项时回退 `targetedURL`），按首次出现顺序去重。
    private func selectedLocalFilePaths() -> [String] {
        let controller = FIFinderSyncController.default()
        let rawURLs: [URL]
        if let selected = controller.selectedItemURLs(), !selected.isEmpty {
            rawURLs = selected
        } else if let targeted = controller.targetedURL() {
            rawURLs = [targeted]
        } else {
            rawURLs = []
        }

        var seen = Set<String>()
        var paths: [String] = []
        for url in rawURLs where url.isFileURL {
            let path = url.standardizedFileURL.path
            if !path.isEmpty && seen.insert(path).inserted {
                paths.append(path)
            }
        }
        return paths
    }

    /// 加载扩展包内的应用图标并缩放至菜单图标尺寸。
    private static func menuIcon() -> NSImage? {
        let bundle = Bundle.main
        let iconURL = bundle.url(forResource: "AppIcon", withExtension: "icns")
            ?? bundle.url(forResource: "AppIcon", withExtension: "png")
        guard let iconURL, let image = NSImage(contentsOf: iconURL) else {
            return nil
        }
        image.size = NSSize(width: 16, height: 16)
        return image
    }

    /// 清理超过保留时长的历史清单文件，避免缓存目录累积无效文件。
    private static func pruneExpiredManifests(in directory: URL) {
        let fileManager = FileManager.default
        let cutoff = Date().addingTimeInterval(-Config.manifestRetentionSeconds)
        guard let items = try? fileManager.contentsOfDirectory(
            at: directory,
            includingPropertiesForKeys: [.contentModificationDateKey],
            options: [.skipsHiddenFiles]
        ) else {
            return
        }
        for url in items where url.pathExtension.lowercased() == "json" {
            let values = try? url.resourceValues(forKeys: [.contentModificationDateKey])
            if let modified = values?.contentModificationDate, modified < cutoff {
                try? fileManager.removeItem(at: url)
            }
        }
    }

    @objc private func sendSelection(_ sender: AnyObject?) {
        let paths = selectedLocalFilePaths()
        guard !paths.isEmpty else {
            return
        }

        guard let cachesDir = FileManager.default.urls(for: .cachesDirectory, in: .userDomainMask).first else {
            showFailureAlert("无法定位扩展缓存目录，请重试。")
            return
        }
        let manifestDir = cachesDir.appendingPathComponent(Config.manifestSubdir, isDirectory: true)
        do {
            try FileManager.default.createDirectory(
                at: manifestDir,
                withIntermediateDirectories: true,
                attributes: nil
            )
        } catch {
            showFailureAlert("无法创建发送清单目录：\(error.localizedDescription)")
            return
        }

        Self.pruneExpiredManifests(in: manifestDir)

        let manifestURL = manifestDir.appendingPathComponent("\(UUID().uuidString).json")
        let payload: [String: Any] = [
            "version": Config.manifestVersion,
            "createdAtISO8601": ISO8601DateFormatter().string(from: Date()),
            "sourceAppBundleID": Bundle.main.bundleIdentifier ?? Config.fallbackBundleID,
            "files": paths,
        ]

        do {
            let data = try JSONSerialization.data(withJSONObject: payload, options: [])
            try data.write(to: manifestURL, options: .atomic)
        } catch {
            showFailureAlert("无法写入发送清单：\(error.localizedDescription)")
            return
        }

        var components = URLComponents()
        components.scheme = Config.urlScheme
        components.host = Config.urlHost
        components.queryItems = [
            URLQueryItem(name: Config.manifestQueryKey, value: manifestURL.path)
        ]

        guard let openURL = components.url else {
            try? FileManager.default.removeItem(at: manifestURL)
            showFailureAlert("无法构造小米互联打开链接。")
            return
        }

        let opened = NSWorkspace.shared.open(openURL)
        if !opened {
            try? FileManager.default.removeItem(at: manifestURL)
            showFailureAlert("未能打开小米互联，请确认已将应用安装至应用程序目录。")
        }
    }

    private func showFailureAlert(_ message: String) {
        let alert = NSAlert()
        alert.messageText = "无法使用小米互传发送"
        alert.informativeText = message
        alert.alertStyle = .warning
        alert.addButton(withTitle: "好")
        alert.runModal()
    }
}
