import AppKit
import DeskPaneCore

final class AppDelegate: NSObject, NSApplicationDelegate, NSMenuItemValidation, NSMenuDelegate {
    private var mainWindowController: PreviewWindowController?
    private var toggleControlsMenuItem: NSMenuItem?
    private var hideLocalCursorMenuItem: NSMenuItem?
    private var audioMenu: NSMenu?
    private var audioStatusMenuItem: NSMenuItem?
    private var audioMuteMenuItem: NSMenuItem?
    private var audioInputSubmenu: NSMenu?
    private var audioOutputSubmenu: NSMenu?
    private var muteWhenInactiveMenuItem: NSMenuItem?
    private var retryAudioPermissionMenuItem: NSMenuItem?

    func applicationDidFinishLaunching(_ notification: Notification) {
        let controller = PreviewWindowController()
        mainWindowController = controller
        controller.onWindowChromeStateChange = { [weak self] state in
            self?.syncWindowChromeMenus(state)
        }
        controller.onAudioStateChange = { [weak self] _ in
            self?.syncAudioMenus()
        }
        controller.onAudioDevicesChange = { [weak self] _ in
            self?.rebuildAudioDeviceSubmenus()
        }
        setupMenus()
        syncWindowChromeMenus(controller.windowChromeState)
        syncAudioMenus()
        rebuildAudioDeviceSubmenus()
        controller.showWindow(nil)
        NSApp.activate(ignoringOtherApps: true)
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool {
        true
    }

    @objc private func toggleFullScreenControls(_ sender: NSMenuItem) {
        mainWindowController?.toggleFullScreenControls()
    }

    @objc private func toggleHideLocalCursor(_ sender: NSMenuItem) {
        guard let controller = mainWindowController else { return }
        let nextEnabled = !controller.isHideLocalCursorEnabled
        controller.setHideLocalCursorEnabled(nextEnabled)
        sender.state = nextEnabled ? .on : .off
    }

    @objc private func toggleAudioMute(_ sender: NSMenuItem) {
        mainWindowController?.toggleAudioMute()
        syncAudioMenus()
    }

    @objc private func selectAudioInputAuto(_ sender: NSMenuItem) {
        mainWindowController?.setAudioInputSelection(.auto)
        rebuildAudioDeviceSubmenus()
        syncAudioMenus()
    }

    @objc private func selectAudioInputOff(_ sender: NSMenuItem) {
        mainWindowController?.setAudioInputSelection(.off)
        rebuildAudioDeviceSubmenus()
        syncAudioMenus()
    }

    @objc private func selectAudioInputDevice(_ sender: NSMenuItem) {
        guard let uid = sender.representedObject as? String else { return }
        mainWindowController?.setAudioInputSelection(.device(uid: uid))
        rebuildAudioDeviceSubmenus()
        syncAudioMenus()
    }

    @objc private func selectAudioOutputSystemDefault(_ sender: NSMenuItem) {
        mainWindowController?.setAudioOutputSelection(.systemDefault)
        rebuildAudioDeviceSubmenus()
        syncAudioMenus()
    }

    @objc private func selectAudioOutputDevice(_ sender: NSMenuItem) {
        guard let uid = sender.representedObject as? String else { return }
        mainWindowController?.setAudioOutputSelection(.device(uid: uid))
        rebuildAudioDeviceSubmenus()
        syncAudioMenus()
    }

    @objc private func toggleMuteWhenWindowInactive(_ sender: NSMenuItem) {
        guard let controller = mainWindowController else { return }
        let nextEnabled = !controller.audioPreferences.muteWhenWindowInactive
        controller.setAudioMuteWhenWindowInactive(nextEnabled)
        syncAudioMenus()
    }

    @objc private func retryAudioPermission(_ sender: NSMenuItem) {
        mainWindowController?.retryAudioPermission()
        syncAudioMenus()
    }

    func menuNeedsUpdate(_ menu: NSMenu) {
        if menu === audioMenu {
            syncAudioMenus()
        } else if menu === audioInputSubmenu {
            populateAudioInputMenu(menu)
        } else if menu === audioOutputSubmenu {
            populateAudioOutputMenu(menu)
        }
    }

    func validateMenuItem(_ menuItem: NSMenuItem) -> Bool {
        if menuItem === toggleControlsMenuItem {
            let state = mainWindowController?.windowChromeState ?? WindowChromeState()
            menuItem.title = state.toggleControlsMenuTitle
            return state.canToggleControls
        }
        if menuItem === hideLocalCursorMenuItem {
            menuItem.state = (mainWindowController?.isHideLocalCursorEnabled ?? true) ? .on : .off
            return true
        }
        if menuItem === audioMuteMenuItem {
            let muted = mainWindowController?.audioPreferences.isMuted ?? false
            menuItem.title = muted ? "Unmute" : "Mute"
            return true
        }
        if menuItem === muteWhenInactiveMenuItem {
            let enabled = mainWindowController?.audioPreferences.muteWhenWindowInactive ?? false
            menuItem.state = enabled ? .on : .off
            return true
        }
        if menuItem === retryAudioPermissionMenuItem {
            let denied = mainWindowController?.audioState.isPermissionDenied ?? false
            menuItem.isHidden = !denied
            return denied
        }
        return true
    }

    private func syncWindowChromeMenus(_ state: WindowChromeState) {
        toggleControlsMenuItem?.title = state.toggleControlsMenuTitle
        toggleControlsMenuItem?.isEnabled = state.canToggleControls
    }

    private func syncAudioMenus() {
        let prefs = mainWindowController?.audioPreferences ?? AudioPreferences()
        let liveStatus = mainWindowController?.audioLiveStatusSummary ?? "Idle"
        audioStatusMenuItem?.title = "Status: \(liveStatus)"
        audioMuteMenuItem?.title = prefs.isMuted ? "Unmute" : "Mute"
        muteWhenInactiveMenuItem?.state = prefs.muteWhenWindowInactive ? .on : .off
        let denied = mainWindowController?.audioState.isPermissionDenied ?? false
        retryAudioPermissionMenuItem?.isHidden = !denied
        retryAudioPermissionMenuItem?.isEnabled = denied
    }

    private func rebuildAudioDeviceSubmenus() {
        if let inputMenu = audioInputSubmenu {
            populateAudioInputMenu(inputMenu)
        }
        if let outputMenu = audioOutputSubmenu {
            populateAudioOutputMenu(outputMenu)
        }
    }

    private func populateAudioInputMenu(_ menu: NSMenu) {
        menu.removeAllItems()
        let selection = mainWindowController?.audioPreferences.inputSelection ?? .auto
        let snapshot = mainWindowController?.audioDeviceSnapshot ?? AudioDeviceListSnapshot()

        let autoItem = NSMenuItem(
            title: "Auto (Follow Capture Card)",
            action: #selector(selectAudioInputAuto(_:)),
            keyEquivalent: ""
        )
        autoItem.target = self
        autoItem.state = (selection == .auto) ? .on : .off
        menu.addItem(autoItem)

        let offItem = NSMenuItem(
            title: "Off",
            action: #selector(selectAudioInputOff(_:)),
            keyEquivalent: ""
        )
        offItem.target = self
        offItem.state = (selection == .off) ? .on : .off
        menu.addItem(offItem)

        if !snapshot.inputs.isEmpty {
            menu.addItem(NSMenuItem.separator())
            for dev in snapshot.inputs {
                let item = NSMenuItem(
                    title: dev.name,
                    action: #selector(selectAudioInputDevice(_:)),
                    keyEquivalent: ""
                )
                item.target = self
                item.representedObject = dev.uid
                item.state = (selection == .device(uid: dev.uid)) ? .on : .off
                menu.addItem(item)
            }
        }

        if case let .device(selectedUID) = selection,
           !snapshot.inputs.contains(where: { $0.uid == selectedUID }) {
            menu.addItem(NSMenuItem.separator())
            let missingItem = NSMenuItem(
                title: "\(selectedUID) (Disconnected)",
                action: nil,
                keyEquivalent: ""
            )
            missingItem.isEnabled = false
            missingItem.state = .on
            menu.addItem(missingItem)
        }
    }

    private func populateAudioOutputMenu(_ menu: NSMenu) {
        menu.removeAllItems()
        let selection = mainWindowController?.audioPreferences.outputSelection ?? .systemDefault
        let snapshot = mainWindowController?.audioDeviceSnapshot ?? AudioDeviceListSnapshot()

        let defaultTitle: String
        if let defaultDev = snapshot.defaultOutputDevice {
            defaultTitle = "System Default (\(defaultDev.name))"
        } else {
            defaultTitle = "System Default"
        }
        let defaultItem = NSMenuItem(
            title: defaultTitle,
            action: #selector(selectAudioOutputSystemDefault(_:)),
            keyEquivalent: ""
        )
        defaultItem.target = self
        defaultItem.state = (selection == .systemDefault) ? .on : .off
        menu.addItem(defaultItem)

        if !snapshot.outputs.isEmpty {
            menu.addItem(NSMenuItem.separator())
            for dev in snapshot.outputs {
                let item = NSMenuItem(
                    title: dev.name,
                    action: #selector(selectAudioOutputDevice(_:)),
                    keyEquivalent: ""
                )
                item.target = self
                item.representedObject = dev.uid
                item.state = (selection == .device(uid: dev.uid)) ? .on : .off
                menu.addItem(item)
            }
        }

        if case let .device(selectedUID) = selection,
           !snapshot.outputs.contains(where: { $0.uid == selectedUID }) {
            menu.addItem(NSMenuItem.separator())
            let missingItem = NSMenuItem(
                title: "\(selectedUID) (Disconnected)",
                action: nil,
                keyEquivalent: ""
            )
            missingItem.isEnabled = false
            missingItem.state = .on
            menu.addItem(missingItem)
        }
    }

    private func setupMenus() {
        let mainMenu = NSMenu()
        let appMenuItem = NSMenuItem()
        mainMenu.addItem(appMenuItem)

        let appMenu = NSMenu()
        appMenu.addItem(
            withTitle: "Quit DeskPane",
            action: #selector(NSApplication.terminate(_:)),
            keyEquivalent: "q"
        )
        appMenuItem.submenu = appMenu

        let viewMenuItem = NSMenuItem()
        mainMenu.addItem(viewMenuItem)

        let viewMenu = NSMenu(title: "View")
        let toggleControlsItem = NSMenuItem(
            title: WindowChromeState().toggleControlsMenuTitle,
            action: #selector(toggleFullScreenControls(_:)),
            keyEquivalent: "t"
        )
        toggleControlsItem.keyEquivalentModifierMask = [.option, .command]
        toggleControlsItem.target = self
        viewMenu.addItem(toggleControlsItem)
        toggleControlsMenuItem = toggleControlsItem

        viewMenu.addItem(NSMenuItem.separator())

        let fullScreenItem = NSMenuItem(
            title: "Enter Full Screen",
            action: #selector(NSWindow.toggleFullScreen(_:)),
            keyEquivalent: "f"
        )
        fullScreenItem.keyEquivalentModifierMask = [.control, .command]
        viewMenu.addItem(fullScreenItem)
        viewMenuItem.submenu = viewMenu

        let controlMenuItem = NSMenuItem()
        mainMenu.addItem(controlMenuItem)

        let controlMenu = NSMenu(title: "Control")
        let hideCursorItem = NSMenuItem(
            title: "Hide Local Cursor (Remote Cursor Mode)",
            action: #selector(toggleHideLocalCursor(_:)),
            keyEquivalent: ""
        )
        hideCursorItem.target = self
        hideCursorItem.state = (mainWindowController?.isHideLocalCursorEnabled ?? true) ? .on : .off
        controlMenu.addItem(hideCursorItem)
        hideLocalCursorMenuItem = hideCursorItem
        controlMenuItem.submenu = controlMenu

        let audioMenuItem = NSMenuItem()
        mainMenu.addItem(audioMenuItem)

        let audioMenu = NSMenu(title: "Audio")
        audioMenu.delegate = self
        self.audioMenu = audioMenu

        let statusItem = NSMenuItem(title: "Status: Idle", action: nil, keyEquivalent: "")
        statusItem.isEnabled = false
        audioMenu.addItem(statusItem)
        audioStatusMenuItem = statusItem

        audioMenu.addItem(NSMenuItem.separator())

        let muteItem = NSMenuItem(
            title: "Mute",
            action: #selector(toggleAudioMute(_:)),
            keyEquivalent: "m"
        )
        muteItem.keyEquivalentModifierMask = [.shift, .command]
        muteItem.target = self
        audioMenu.addItem(muteItem)
        audioMuteMenuItem = muteItem

        audioMenu.addItem(NSMenuItem.separator())

        let inputMenuItem = NSMenuItem(title: "Audio Input", action: nil, keyEquivalent: "")
        let inputMenu = NSMenu(title: "Audio Input")
        inputMenu.delegate = self
        inputMenuItem.submenu = inputMenu
        audioMenu.addItem(inputMenuItem)
        audioInputSubmenu = inputMenu

        let outputMenuItem = NSMenuItem(title: "Audio Output", action: nil, keyEquivalent: "")
        let outputMenu = NSMenu(title: "Audio Output")
        outputMenu.delegate = self
        outputMenuItem.submenu = outputMenu
        audioMenu.addItem(outputMenuItem)
        audioOutputSubmenu = outputMenu

        audioMenu.addItem(NSMenuItem.separator())

        let muteInactiveItem = NSMenuItem(
            title: "Mute When Window Inactive",
            action: #selector(toggleMuteWhenWindowInactive(_:)),
            keyEquivalent: ""
        )
        muteInactiveItem.target = self
        muteInactiveItem.state = (mainWindowController?.audioPreferences.muteWhenWindowInactive ?? false) ? .on : .off
        audioMenu.addItem(muteInactiveItem)
        muteWhenInactiveMenuItem = muteInactiveItem

        let retryPermissionItem = NSMenuItem(
            title: "Retry Microphone Permission",
            action: #selector(retryAudioPermission(_:)),
            keyEquivalent: ""
        )
        retryPermissionItem.target = self
        retryPermissionItem.isHidden = true
        audioMenu.addItem(retryPermissionItem)
        retryAudioPermissionMenuItem = retryPermissionItem

        audioMenuItem.submenu = audioMenu

        NSApp.mainMenu = mainMenu
    }
}
