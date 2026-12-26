import AppKit
import AVFoundation
import DeskPaneCore
import os

final class PreviewWindowController: NSWindowController, NSWindowDelegate {
    private static let logger = Logger(subsystem: "com.deskpane.client", category: "PreviewWindow")
    private let topBar = NSStackView()
    private let statusBar = NSStackView()
    private let videoCanvas = VideoCanvasView()
    private let videoStatusLabel = NSTextField(labelWithString: "Video: Idle")
    private let hostStatusLabel = NSTextField(labelWithString: "Host: Disconnected")
    private let audioStatusLabel = NSTextField(labelWithString: "Audio: Idle")
    private let statsLabel = NSTextField(labelWithString: "")

    private var controlsVisibleVideoConstraints: [NSLayoutConstraint] = []
    private var fullBleedVideoConstraints: [NSLayoutConstraint] = []

    private let videoDevicePopup = NSPopUpButton(frame: .zero, pullsDown: false)
    private let hostPopup = NSPopUpButton(frame: .zero, pullsDown: false)
    private let displayPopup = NSPopUpButton(frame: .zero, pullsDown: false)
    private let connectButton = NSButton(title: "Connect", target: nil, action: nil)
    private let pairButton = NSButton(title: "Pair...", target: nil, action: nil)
    private let controlToggle = NSButton(checkboxWithTitle: "Control", target: nil, action: nil)
    private let clipboardToggle = NSButton(checkboxWithTitle: "Clipboard", target: nil, action: nil)
    private let audioMuteButton = NSButton(title: "", target: nil, action: nil)
    private let audioVolumeSlider = NSSlider(value: 1.0, minValue: 0.0, maxValue: 1.0, target: nil, action: nil)

    private let pairingStore = PairingStore()
    private var storeData: ClientStoreData
    private var devices: [VideoDeviceDescriptor] = []
    private var activeDeviceDescriptor: VideoDeviceDescriptor?
    private var activeVideoSource: VideoSource?
    private let hostConnection = HostConnection()
    private let inputController = InputSessionController()
    private let cursorController = CursorPresentationController()
    private let chromeController = WindowChromeController()
    private let audioController = AudioPassthroughController()
    private let clipboardSync: ClipboardSyncManager

    private var activeHostRecord: PairedHostRecord?
    private var remoteDisplays: [DisplayInfo] = []
    private var statsTimer: Timer?
    private var statsTickCount: UInt64 = 0
    private var deviceObservers: [NSObjectProtocol] = []
    private var appLifecycleObservers: [NSObjectProtocol] = []
    private var isWindowKeyActive: Bool = false
    private var presentedFrameCount: UInt64 = 0
    private var presentationErrorCount: UInt64 = 0
    private var lastPresentationErrorCode: OSStatus?

    /// Reserved Plan 2 (`CursorMode.localSynced`) extension point so future Host cursor shape
    /// updates can be routed straight into `CursorPresentationController` without rewriting
    /// `PreviewWindowController` or `VideoCanvasView`.
    var remoteCursorShapeSink: RemoteCursorShapeSink {
        cursorController
    }

    var isHideLocalCursorEnabled: Bool {
        cursorController.hideLocalCursorEnabled
    }

    var windowChromeState: WindowChromeState {
        chromeController.state
    }

    var onWindowChromeStateChange: ((WindowChromeState) -> Void)?

    var audioState: AudioPassthroughState {
        audioController.state
    }

    var audioPreferences: AudioPreferences {
        audioController.preferences
    }

    var audioEffectiveMuted: Bool {
        audioController.effectiveMuted
    }

    var audioDeviceSnapshot: AudioDeviceListSnapshot {
        audioController.deviceSnapshot
    }

    var audioLiveStatusSummary: String {
        formatAudioStatusSummary(
            state: audioController.state,
            telemetry: audioController.currentTelemetry(),
            snapshot: audioController.deviceSnapshot,
            prefs: audioController.preferences
        )
    }

    var onAudioStateChange: ((AudioPassthroughState) -> Void)?
    var onAudioDevicesChange: ((AudioDeviceListSnapshot) -> Void)?

    func toggleAudioMute() {
        if audioController.state.isPermissionDenied {
            audioController.retryAuthorization()
        } else {
            audioController.toggleMuted()
        }
        syncAudioControls()
    }

    func setAudioInputSelection(_ selection: AudioInputSelection) {
        audioController.setInputSelection(selection)
        syncAudioControls()
    }

    func setAudioOutputSelection(_ selection: AudioOutputSelection) {
        audioController.setOutputSelection(selection)
        syncAudioControls()
    }

    func setAudioMuteWhenWindowInactive(_ enabled: Bool) {
        audioController.setMuteWhenWindowInactive(enabled)
        syncAudioControls()
    }

    func retryAudioPermission() {
        audioController.retryAuthorization()
        syncAudioControls()
    }

    func setHideLocalCursorEnabled(_ enabled: Bool) {
        cursorController.setHideLocalCursorEnabled(enabled)
        videoCanvas.refreshCursorPresentation()
    }

    func toggleFullScreenControls() {
        guard chromeController.state.canToggleControls else { return }
        if inputController.isForwardingActive {
            inputController.releaseAll(reason: "chrome_toggle")
        }
        chromeController.toggleControls()
    }

    init() {
        self.storeData = pairingStore.load()
        self.clipboardSync = ClipboardSyncManager(localDeviceId: storeData.clientId)

        let window = NSWindow(
            contentRect: NSRect(x: 0, y: 0, width: 1280, height: 780),
            styleMask: [.titled, .closable, .miniaturizable, .resizable],
            backing: .buffered,
            defer: false
        )
        window.title = "DeskPane"
        window.minSize = NSSize(width: 640, height: 420)
        window.collectionBehavior.insert(.fullScreenPrimary)
        window.center()

        super.init(window: window)
        window.delegate = self

        setupUI()
        wireControllers()
        refreshVideoDevices()
        installDeviceHotPlugObservers()
        installAppLifecycleObservers()
        refreshPairedHostsPopup()
        startStatsTimer()
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("init(coder:) has not been implemented")
    }

    deinit {
        statsTimer?.invalidate()
        let center = NotificationCenter.default
        for observer in deviceObservers {
            center.removeObserver(observer)
        }
        for observer in appLifecycleObservers {
            center.removeObserver(observer)
        }
        videoCanvas.cursorController = nil
        chromeController.onStateChange = nil
        onWindowChromeStateChange = nil
        onAudioStateChange = nil
        onAudioDevicesChange = nil
        audioController.shutdown()
        clipboardSync.stopPolling()
        stopActiveVideoSource()
        hostConnection.disconnect()
    }

    override func showWindow(_ sender: Any?) {
        super.showWindow(sender)
        updateWindowKeyState(window?.isKeyWindow ?? false)
    }

    private func setupUI() {
        guard let contentView = window?.contentView else { return }

        topBar.orientation = .horizontal
        topBar.alignment = .centerY
        topBar.spacing = 8
        topBar.edgeInsets = NSEdgeInsets(top: 6, left: 10, bottom: 6, right: 10)
        topBar.translatesAutoresizingMaskIntoConstraints = false

        videoDevicePopup.target = self
        videoDevicePopup.action = #selector(videoDeviceChanged)
        hostPopup.target = self
        hostPopup.action = #selector(hostSelectionChanged)
        displayPopup.target = self
        displayPopup.action = #selector(displaySelectionChanged)
        displayPopup.isEnabled = false

        connectButton.target = self
        connectButton.action = #selector(connectOrDisconnectPressed)
        pairButton.target = self
        pairButton.action = #selector(pairPressed)
        controlToggle.target = self
        controlToggle.action = #selector(controlToggleChanged)
        clipboardToggle.target = self
        clipboardToggle.action = #selector(clipboardToggleChanged)
        clipboardToggle.isEnabled = false

        audioMuteButton.bezelStyle = .texturedRounded
        audioMuteButton.imagePosition = .imageOnly
        audioMuteButton.target = self
        audioMuteButton.action = #selector(audioMuteButtonPressed)
        audioMuteButton.translatesAutoresizingMaskIntoConstraints = false
        audioMuteButton.widthAnchor.constraint(equalToConstant: 28).isActive = true

        audioVolumeSlider.isContinuous = true
        audioVolumeSlider.controlSize = .small
        audioVolumeSlider.target = self
        audioVolumeSlider.action = #selector(audioVolumeSliderChanged)
        audioVolumeSlider.translatesAutoresizingMaskIntoConstraints = false
        audioVolumeSlider.widthAnchor.constraint(equalToConstant: 84).isActive = true
        audioVolumeSlider.toolTip = "Audio Passthrough Volume"

        topBar.addArrangedSubview(NSTextField(labelWithString: "Video:"))
        topBar.addArrangedSubview(videoDevicePopup)
        topBar.addArrangedSubview(NSTextField(labelWithString: "Host:"))
        topBar.addArrangedSubview(hostPopup)
        topBar.addArrangedSubview(connectButton)
        topBar.addArrangedSubview(pairButton)
        topBar.addArrangedSubview(NSTextField(labelWithString: "Display:"))
        topBar.addArrangedSubview(displayPopup)
        topBar.addArrangedSubview(controlToggle)
        topBar.addArrangedSubview(clipboardToggle)
        topBar.addArrangedSubview(audioMuteButton)
        topBar.addArrangedSubview(audioVolumeSlider)

        videoCanvas.translatesAutoresizingMaskIntoConstraints = false

        statusBar.orientation = .horizontal
        statusBar.alignment = .centerY
        statusBar.spacing = 16
        statusBar.edgeInsets = NSEdgeInsets(top: 4, left: 10, bottom: 4, right: 10)
        statusBar.translatesAutoresizingMaskIntoConstraints = false

        videoStatusLabel.font = NSFont.monospacedSystemFont(ofSize: 11, weight: .regular)
        hostStatusLabel.font = NSFont.monospacedSystemFont(ofSize: 11, weight: .regular)
        audioStatusLabel.font = NSFont.monospacedSystemFont(ofSize: 11, weight: .regular)
        statsLabel.font = NSFont.monospacedSystemFont(ofSize: 11, weight: .regular)
        statsLabel.textColor = .secondaryLabelColor

        statusBar.addArrangedSubview(videoStatusLabel)
        statusBar.addArrangedSubview(hostStatusLabel)
        statusBar.addArrangedSubview(audioStatusLabel)
        statusBar.addArrangedSubview(NSView())
        statusBar.addArrangedSubview(statsLabel)

        contentView.addSubview(topBar)
        contentView.addSubview(videoCanvas)
        contentView.addSubview(statusBar)

        controlsVisibleVideoConstraints = [
            videoCanvas.topAnchor.constraint(equalTo: topBar.bottomAnchor),
            videoCanvas.bottomAnchor.constraint(equalTo: statusBar.topAnchor)
        ]
        fullBleedVideoConstraints = [
            videoCanvas.topAnchor.constraint(equalTo: contentView.topAnchor),
            videoCanvas.bottomAnchor.constraint(equalTo: contentView.bottomAnchor)
        ]

        NSLayoutConstraint.activate([
            topBar.topAnchor.constraint(equalTo: contentView.topAnchor),
            topBar.leadingAnchor.constraint(equalTo: contentView.leadingAnchor),
            topBar.trailingAnchor.constraint(equalTo: contentView.trailingAnchor),

            videoCanvas.leadingAnchor.constraint(equalTo: contentView.leadingAnchor),
            videoCanvas.trailingAnchor.constraint(equalTo: contentView.trailingAnchor),

            statusBar.leadingAnchor.constraint(equalTo: contentView.leadingAnchor),
            statusBar.trailingAnchor.constraint(equalTo: contentView.trailingAnchor),
            statusBar.bottomAnchor.constraint(equalTo: contentView.bottomAnchor),
            statusBar.heightAnchor.constraint(equalToConstant: 24)
        ])

        applyWindowChromeState(chromeController.state, forceCursorRefresh: false)
    }

    private func applyWindowChromeState(_ state: WindowChromeState, forceCursorRefresh: Bool) {
        let layout = state.layout
        topBar.isHidden = !layout.showsTopBar
        statusBar.isHidden = !layout.showsStatusBar

        if layout.fillsFullContentBounds {
            NSLayoutConstraint.deactivate(controlsVisibleVideoConstraints)
            NSLayoutConstraint.activate(fullBleedVideoConstraints)
        } else {
            NSLayoutConstraint.deactivate(fullBleedVideoConstraints)
            NSLayoutConstraint.activate(controlsVisibleVideoConstraints)
        }

        window?.backgroundColor = layout.usesBlackWindowBackground ? .black : .windowBackgroundColor

        if !layout.showsTopBar {
            let responderInChrome: Bool
            if let responderView = window?.firstResponder as? NSView {
                responderInChrome = responderView.isDescendant(of: topBar)
                    || responderView.isDescendant(of: statusBar)
            } else {
                responderInChrome = false
            }
            if responderInChrome || inputController.userControlEnabled {
                window?.makeFirstResponder(videoCanvas)
            }
        }

        window?.contentView?.layoutSubtreeIfNeeded()
        videoCanvas.refreshGeometryAndCursorPresentation(forceReapplyCursor: forceCursorRefresh)
        onWindowChromeStateChange?(state)
    }

    private func wireControllers() {
        chromeController.onStateChange = { [weak self] newState in
            self?.applyWindowChromeState(newState, forceCursorRefresh: true)
        }
        videoCanvas.inputController = inputController
        videoCanvas.cursorController = cursorController
        videoCanvas.onPresentedFrame = { [weak self] _ in
            self?.presentedFrameCount &+= 1
        }
        videoCanvas.onPresentationError = { [weak self] status, message in
            guard let self else { return }
            self.presentationErrorCount &+= 1
            self.lastPresentationErrorCode = status
            Self.logger.error("Presentation error (OSStatus=\(status)): \(message, privacy: .public)")
        }

        inputController.onEmitMessage = { [weak self] msg in
            self?.hostConnection.send(msg)
        }
        inputController.onBeforePaste = { [weak self] proceed in
            guard let self else { proceed(); return }
            self.clipboardSync.syncBeforePaste(completion: proceed)
        }

        clipboardSync.onSendMessage = { [weak self] msg in
            self?.hostConnection.send(msg)
        }
        clipboardSync.onPasteFailed = { [weak self] in
            self?.hostStatusLabel.stringValue = "Paste cancelled. Copy again and retry."
        }
        clipboardSync.startPolling()

        hostConnection.onStateChange = { [weak self] newState in
            DispatchQueue.main.async {
                self?.handleHostStateChange(newState)
            }
        }

        hostConnection.onMessage = { [weak self] msg in
            DispatchQueue.main.async {
                self?.handleIncomingHostMessage(msg)
            }
        }

        audioController.onStateChange = { [weak self] newState in
            DispatchQueue.main.async {
                self?.syncAudioControls(stateOverride: newState)
                self?.onAudioStateChange?(newState)
            }
        }
        audioController.onDevicesChange = { [weak self] snapshot in
            DispatchQueue.main.async {
                self?.onAudioDevicesChange?(snapshot)
            }
        }
        syncAudioControls()
    }

    private func installDeviceHotPlugObservers() {
        let center = NotificationCenter.default
        let connected = center.addObserver(
            forName: AVCaptureDevice.wasConnectedNotification,
            object: nil,
            queue: .main
        ) { [weak self] note in
            let name = (note.object as? AVCaptureDevice)?.localizedName ?? "unknown"
            Self.logger.info("Capture device connected: \(name, privacy: .public)")
            self?.refreshVideoDevices()
        }
        let disconnected = center.addObserver(
            forName: AVCaptureDevice.wasDisconnectedNotification,
            object: nil,
            queue: .main
        ) { [weak self] note in
            let name = (note.object as? AVCaptureDevice)?.localizedName ?? "unknown"
            Self.logger.info("Capture device disconnected: \(name, privacy: .public)")
            self?.refreshVideoDevices()
        }
        deviceObservers = [connected, disconnected]
    }

    private func installAppLifecycleObservers() {
        let center = NotificationCenter.default
        let resignActive = center.addObserver(
            forName: NSApplication.willResignActiveNotification,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            guard let self else { return }
            self.inputController.setWindowFocused(false)
            self.updateWindowKeyState(false)
        }
        let becomeActive = center.addObserver(
            forName: NSApplication.didBecomeActiveNotification,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            guard let self else { return }
            let isKey = self.window?.isKeyWindow ?? false
            self.inputController.setWindowFocused(isKey)
            self.updateWindowKeyState(isKey)
        }
        appLifecycleObservers = [resignActive, becomeActive]
    }

    private func updateWindowKeyState(_ isKey: Bool) {
        isWindowKeyActive = isKey
        cursorController.setWindowKey(isKey)
        videoCanvas.refreshCursorPresentation()
        audioController.setWindowActive(isKey)
    }

    private func syncCursorControllerState() {
        let connected = hostConnection.state.isConnected
        let effectiveControlEnabled = inputController.userControlEnabled
            && inputController.hostControlEnabled
            && inputController.videoSignalActive
        cursorController.update { state in
            state.isConnected = connected
            if !connected {
                state.remoteCursorShape = nil
            }
            state.controlEnabled = effectiveControlEnabled
            state.isWindowKey = isWindowKeyActive
        }
        videoCanvas.refreshCursorPresentation()
    }

    private func refreshVideoDevices() {
        let previousDevices = devices
        let newDevices = CaptureVideoSource.listDevices()
        let decision = CaptureVideoSource.resolveHotPlugSelection(
            previousDevices: previousDevices,
            newDevices: newDevices,
            currentDeviceId: activeDeviceDescriptor?.id
        )

        devices = newDevices
        videoDevicePopup.removeAllItems()
        for dev in devices {
            let suffix = dev.supports4K60NV12 ? " [4K60 NV12]" : ""
            videoDevicePopup.addItem(withTitle: dev.name + suffix)
        }

        switch decision {
        case let .keepCurrent(index):
            videoDevicePopup.selectItem(at: index)
            activeDeviceDescriptor = devices[index]
            audioController.setActiveVideoDevice(devices[index])
        case let .switchTo(index):
            videoDevicePopup.selectItem(at: index)
            selectVideoDevice(at: index)
        case .clear:
            stopActiveVideoSource()
            activeDeviceDescriptor = nil
            audioController.setActiveVideoDevice(nil)
            resetPresentationStats()
            videoCanvas.clearDisplay()
            inputController.setVideoSignalActive(false)
            syncCursorControllerState()
            videoStatusLabel.stringValue = "Video: No Video Source"
        }
    }

    private func resetPresentationStats() {
        presentedFrameCount = 0
        presentationErrorCount = 0
        lastPresentationErrorCode = nil
    }

    private func stopActiveVideoSource() {
        guard let previous = activeVideoSource else { return }
        previous.onFrame = nil
        previous.onSignalStateChange = nil
        previous.stop()
        activeVideoSource = nil
    }

    private func selectVideoDevice(at index: Int) {
        guard index >= 0 && index < devices.count else { return }
        stopActiveVideoSource()
        resetPresentationStats()
        videoCanvas.clearDisplay()
        inputController.setVideoSignalActive(false)
        syncCursorControllerState()

        let desc = devices[index]
        activeDeviceDescriptor = desc
        videoDevicePopup.selectItem(at: index)
        Self.logger.info("Selecting video device: \(desc.name, privacy: .public) (id=\(desc.id, privacy: .public), external=\(desc.isExternal))")
        audioController.setActiveVideoDevice(desc)

        let source: VideoSource
        if desc.isTestPattern {
            source = TestPatternVideoSource(
                dimensions: VideoDimensions(width: 1920, height: 1080),
                targetFPS: 60.0
            )
        } else {
            source = CaptureVideoSource(deviceId: desc.id, deviceName: desc.name)
        }

        source.onFrame = { [weak self] frame in
            self?.videoCanvas.enqueueFrame(frame)
        }
        source.onSignalStateChange = { [weak self, weak source] state in
            DispatchQueue.main.async {
                guard let self, let source, self.activeVideoSource === source else { return }
                self.videoStatusLabel.stringValue = "Video: \(state.statusDescription)"
                self.inputController.setVideoSignalActive(state.isReceivingSignal)
                self.syncCursorControllerState()
            }
        }
        activeVideoSource = source
        source.start()
    }

    private func refreshPairedHostsPopup() {
        showPairedHosts(pairingStore.load())
    }

    /// The rows follow `storeData`. Another client may have changed its order,
    /// so keep the selected device and not its position.
    private func showPairedHosts(_ updated: ClientStoreData) {
        let row = hostPopup.indexOfSelectedItem
        let selected = storeData.hosts.indices.contains(row) ? storeData.hosts[row].hostId : nil
        storeData = updated
        hostPopup.removeAllItems()
        if storeData.hosts.isEmpty {
            hostPopup.addItem(withTitle: "(No paired hosts)")
            connectButton.isEnabled = hostConnection.state.isConnected
        } else {
            for h in storeData.hosts {
                hostPopup.addItem(withTitle: "\(h.hostName) (\(h.address):\(h.port))")
            }
            if let index = storeData.hosts.firstIndex(where: { $0.hostId == selected }) {
                hostPopup.selectItem(at: index)
            }
            connectButton.isEnabled = true
        }
    }

    private func handleHostStateChange(_ state: HostConnectionState) {
        hostStatusLabel.stringValue = "Host: \(state.statusDescription)"
        switch state {
        case let .connected(welcome):
            connectButton.title = "Disconnect"
            remoteDisplays = welcome.displays
            populateDisplaysPopup(selectedId: welcome.selectedDisplay?.id)
            clipboardToggle.isEnabled = true
            pairingStore.retryUnsavedOff()
            let clip = clipboardSync.beginSession(saved: activeHostRecord?.clipboardEnabled, host: welcome.clipboardEnabled)
            clipboardToggle.state = clip ? .on : .off
            inputController.setHostState(connected: true, hostControlEnabled: welcome.controlEnabled)
            if let preferred = activeHostRecord?.selectedDisplayId,
               preferred != welcome.selectedDisplay?.id,
               welcome.displays.contains(where: { $0.id == preferred }) {
                hostConnection.send(WireMessage.v1(.selectDisplay(SelectDisplay(displayId: preferred))))
            }
        case .disconnected, .failed:
            connectButton.title = "Connect"
            displayPopup.isEnabled = false
            clipboardToggle.isEnabled = false
            clipboardSync.setSessionConnected(false, initialClipboardEnabled: false)
            inputController.setHostState(connected: false, hostControlEnabled: false)
        case .connecting, .pairing:
            connectButton.title = "Cancel"
        }
        syncCursorControllerState()
    }

    private func handleIncomingHostMessage(_ msg: WireMessage) {
        switch msg.body {
        case let .displayState(ds):
            remoteDisplays = ds.displays
            populateDisplaysPopup(selectedId: ds.selectedDisplayId)
            inputController.notifyDisplayChanged()
        case let .controlState(cs):
            inputController.setHostState(connected: hostConnection.state.isConnected, hostControlEnabled: cs.active)
            syncCursorControllerState()
        case let .clipboardUpdate(upd):
            _ = clipboardSync.handleRemoteUpdate(upd)
        case let .clipboardAck(ack):
            clipboardSync.handleHostAck(ack)
        default:
            break
        }
    }

    private func populateDisplaysPopup(selectedId: String?) {
        displayPopup.removeAllItems()
        for d in remoteDisplays {
            displayPopup.addItem(withTitle: "\(d.name) (\(d.width)×\(d.height))")
        }
        displayPopup.isEnabled = !remoteDisplays.isEmpty
        if let selectedId, let idx = remoteDisplays.firstIndex(where: { $0.id == selectedId }) {
            displayPopup.selectItem(at: idx)
        }
    }

    private func startStatsTimer() {
        statsTimer = Timer.scheduledTimer(withTimeInterval: 1.0, repeats: true) { [weak self] _ in
            guard let self, let src = self.activeVideoSource else { return }
            let st = src.stats
            let shown = self.presentedFrameCount
            let errs = self.presentationErrorCount
            let errSuffix: String
            if errs > 0, let code = self.lastPresentationErrorCode {
                errSuffix = " | err: \(errs) (\(code))"
            } else {
                errSuffix = " | err: \(errs)"
            }
            self.statsLabel.stringValue = String(
                format: "%.1f fps | rx: %llu | show: %llu | drop: %llu%@",
                st.measuredFPS,
                st.receivedFrames,
                shown,
                st.droppedFrames,
                errSuffix
            )
            self.syncAudioControls()
            self.statsTickCount &+= 1
            if self.statsTickCount == 3 || self.statsTickCount % 10 == 0 {
                let devName = self.activeDeviceDescriptor?.name ?? "none"
                let audioTelemetrySuffix: String
                if let audioTelemetry = self.audioController.currentTelemetry() {
                    audioTelemetrySuffix = String(
                        format: " | audio: %.1fms in=%.1fdBFS out=%.1fdBFS inF=%llu outF=%llu ur=%llu or=%llu drift=%.0fppm err=%d",
                        audioTelemetry.estimatedTotalLatencyMs,
                        audioTelemetry.ringStats.inputPeakDBFS,
                        audioTelemetry.ringStats.outputPeakDBFS,
                        audioTelemetry.ringStats.inputFramesWritten,
                        audioTelemetry.ringStats.outputFramesRead,
                        audioTelemetry.ringStats.underrunCount,
                        audioTelemetry.ringStats.overrunCount,
                        audioTelemetry.ringStats.driftCorrectionPPM,
                        audioTelemetry.lastInputRenderError
                    )
                } else {
                    audioTelemetrySuffix = ""
                }
                Self.logger.info(
                    "Telemetry [\(devName, privacy: .public)]: \(src.currentSignalState.statusDescription, privacy: .public) | \(self.statsLabel.stringValue, privacy: .public)\(audioTelemetrySuffix, privacy: .public)"
                )
            }
        }
    }

    // MARK: - Actions

    @objc private func videoDeviceChanged() {
        selectVideoDevice(at: videoDevicePopup.indexOfSelectedItem)
    }

    @objc private func hostSelectionChanged() {}

    @objc private func displaySelectionChanged() {
        let idx = displayPopup.indexOfSelectedItem
        guard idx >= 0 && idx < remoteDisplays.count else { return }
        let disp = remoteDisplays[idx]
        hostConnection.send(WireMessage.v1(.selectDisplay(SelectDisplay(displayId: disp.id))))
        if var rec = activeHostRecord {
            rec.selectedDisplayId = disp.id
            activeHostRecord = rec
            if let updated = try? pairingStore.setDisplay(disp.id, for: rec) {
                showPairedHosts(updated)
            }
        }
    }

    @objc private func connectOrDisconnectPressed() {
        if hostConnection.state.isConnected {
            inputController.releaseAll(reason: "disconnect")
            hostConnection.disconnect()
            return
        }
        let idx = hostPopup.indexOfSelectedItem
        guard idx >= 0 && idx < storeData.hosts.count else { return }
        let rec = storeData.hosts[idx]
        activeHostRecord = rec
        hostConnection.connect(
            record: rec,
            clientId: storeData.clientId,
            clientName: storeData.clientName
        )
    }

    @objc private func pairPressed() {
        guard let window else { return }
        PairingSheetController.present(on: window) { [weak self] form in
            guard let self, let form else { return }
            let expected = self.storeData
            self.hostStatusLabel.stringValue = "Host: Pairing with \(form.address):\(form.port)..."
            HostConnection.pair(
                host: form.address,
                port: form.port,
                expectedFingerprint: form.fingerprint,
                clientId: self.storeData.clientId,
                clientName: self.storeData.clientName,
                pairingCode: form.pairingCode
            ) { result in
                DispatchQueue.main.async {
                    switch result {
                    case let .success(resp):
                        guard resp.approved, let token = resp.authToken else {
                            let err = NSAlert()
                            err.messageText = "Pairing Rejected"
                            err.informativeText = resp.reason ?? "The Windows Host denied the pairing request."
                            err.runModal()
                            self.hostStatusLabel.stringValue = "Host: Pairing rejected"
                            return
                        }
                        let record = PairedHostRecord(
                            hostId: resp.hostId,
                            hostName: resp.hostName,
                            address: form.address,
                            port: form.port,
                            certFingerprint: form.fingerprint,
                            authToken: token
                        )
                        do {
                            self.storeData = try self.pairingStore.upsertHost(record, expected: expected)
                        } catch {
                            self.hostStatusLabel.stringValue = "Host: Could not save pairing. Check the device list and try again."
                            self.refreshPairedHostsPopup()
                            return
                        }
                        self.refreshPairedHostsPopup()
                        self.activeHostRecord = record
                        self.hostConnection.connect(
                            record: record,
                            clientId: self.storeData.clientId,
                            clientName: self.storeData.clientName
                        )
                    case let .failure(error):
                        let err = NSAlert()
                        err.messageText = "Pairing Failed"
                        err.informativeText = error.localizedDescription
                        err.runModal()
                        self.hostStatusLabel.stringValue = "Host: Pairing failed"
                    }
                }
            }
        }
    }

    @objc private func controlToggleChanged() {
        let enabled = controlToggle.state == .on
        inputController.setUserControlEnabled(enabled)
        if enabled {
            window?.makeFirstResponder(videoCanvas)
        }
        syncCursorControllerState()
    }

    private func showUnsavedClipboard(_ enabled: Bool) {
        guard let window else { return }
        let alert = NSAlert()
        alert.alertStyle = .warning
        alert.messageText = "Clipboard Setting Not Saved"
        alert.informativeText = enabled
            ? "Sync is on for this connection. It may be off the next time you connect."
            : "Sync is off, but it may turn on again after you restart DeskPane."
        alert.beginSheetModal(for: window)
    }

    @objc private func clipboardToggleChanged() {
        let enabled = clipboardToggle.state == .on
        clipboardSync.setEnabled(enabled, notifyHost: true)
        if var rec = activeHostRecord {
            rec.clipboardEnabled = enabled
            activeHostRecord = rec
            do {
                showPairedHosts(try pairingStore.setClipboard(enabled, for: rec))
            } catch {
                if let saved = try? pairingStore.reload() {
                    showPairedHosts(saved)
                } else if !enabled, let index = storeData.hosts.firstIndex(where: { $0.hostId == rec.hostId }) {
                    storeData.hosts[index].clipboardEnabled = false
                }
                showUnsavedClipboard(enabled)
            }
        }
    }

    @objc private func audioMuteButtonPressed() {
        toggleAudioMute()
    }

    @objc private func audioVolumeSliderChanged() {
        audioController.setVolume(Float(audioVolumeSlider.doubleValue))
        syncAudioControls()
    }

    private func syncAudioControls(stateOverride: AudioPassthroughState? = nil) {
        let state = stateOverride ?? audioController.state
        let prefs = audioController.preferences
        let muted = audioController.effectiveMuted
        let telemetry = audioController.currentTelemetry()
        let snapshot = audioController.deviceSnapshot

        let summary = formatAudioStatusSummary(
            state: state,
            telemetry: telemetry,
            snapshot: snapshot,
            prefs: prefs
        )
        audioStatusLabel.stringValue = "Audio: \(summary)"
        audioStatusLabel.toolTip = formatAudioStatusTooltip(
            state: state,
            telemetry: telemetry,
            snapshot: snapshot,
            prefs: prefs
        )
        audioVolumeSlider.doubleValue = Double(prefs.volume)
        audioVolumeSlider.isEnabled = prefs.inputSelection != .off

        let symbolName: String
        if state.isPermissionDenied {
            symbolName = "mic.slash.fill"
            audioMuteButton.toolTip = "Microphone permission denied. Grant access in System Settings and click to retry."
        } else if prefs.inputSelection == .off || muted || prefs.volume <= 0.001 {
            symbolName = "speaker.slash.fill"
            audioMuteButton.toolTip = "Unmute Audio (⇧⌘M) — \(summary)"
        } else if prefs.volume < 0.34 {
            symbolName = "speaker.wave.1.fill"
            audioMuteButton.toolTip = "Mute Audio (⇧⌘M) — \(Int((prefs.volume * 100).rounded()))% (\(summary))"
        } else if prefs.volume < 0.67 {
            symbolName = "speaker.wave.2.fill"
            audioMuteButton.toolTip = "Mute Audio (⇧⌘M) — \(Int((prefs.volume * 100).rounded()))% (\(summary))"
        } else {
            symbolName = "speaker.wave.3.fill"
            audioMuteButton.toolTip = "Mute Audio (⇧⌘M) — \(Int((prefs.volume * 100).rounded()))% (\(summary))"
        }

        if let image = NSImage(systemSymbolName: symbolName, accessibilityDescription: "Audio Mute") {
            audioMuteButton.image = image
            audioMuteButton.title = ""
        } else {
            audioMuteButton.image = nil
            audioMuteButton.title = muted ? "Muted" : "Audio"
        }
    }

    private func formatAudioStatusSummary(
        state: AudioPassthroughState,
        telemetry: AudioEngineTelemetry?,
        snapshot: AudioDeviceListSnapshot,
        prefs: AudioPreferences
    ) -> String {
        guard case let .running(inputName, outputName, muted) = state else {
            return state.statusDescription
        }
        let activeOut = AudioDeviceMatcher.resolveOutput(
            selection: prefs.outputSelection,
            availableOutputs: snapshot.outputs,
            defaultOutputDeviceID: snapshot.defaultOutputDeviceID
        )
        let outSuffix = (activeOut?.transportType == .displayPort || activeOut?.transportType == .hdmi)
            ? " [Monitor]"
            : ""

        if muted {
            return "Muted (\(inputName) → \(outputName)\(outSuffix))"
        }
        if let telemetry, telemetry.ringStats.inputFramesWritten > 0 {
            let inDB = Int(telemetry.ringStats.inputPeakDBFS.rounded())
            if !telemetry.ringStats.hasActiveInputSignal {
                return "\(inputName) (Silent \(inDB) dB) → \(outputName)\(outSuffix)"
            }
            return "\(inputName) (\(inDB) dB) → \(outputName)\(outSuffix)"
        }
        return "\(inputName) → \(outputName)\(outSuffix)"
    }

    private func formatAudioStatusTooltip(
        state: AudioPassthroughState,
        telemetry: AudioEngineTelemetry?,
        snapshot: AudioDeviceListSnapshot,
        prefs: AudioPreferences
    ) -> String {
        guard case let .running(inputName, outputName, _) = state else {
            return state.statusDescription
        }
        var lines: [String] = ["Route: \(inputName) → \(outputName)"]
        if let telemetry {
            lines.append(
                String(
                    format: "Input Peak: %.1f dBFS | Output Peak: %.1f dBFS | Latency: %.1f ms",
                    telemetry.ringStats.inputPeakDBFS,
                    telemetry.ringStats.outputPeakDBFS,
                    telemetry.estimatedTotalLatencyMs
                )
            )
            if telemetry.ringStats.inputFramesWritten > 0 && !telemetry.ringStats.hasActiveInputSignal {
                lines.append("Capture card is receiving silence. Check that Windows on the remote PC outputs audio to HDMI.")
            }
        }
        let activeOut = AudioDeviceMatcher.resolveOutput(
            selection: prefs.outputSelection,
            availableOutputs: snapshot.outputs,
            defaultOutputDeviceID: snapshot.defaultOutputDeviceID
        )
        if activeOut?.transportType == .displayPort || activeOut?.transportType == .hdmi {
            lines.append("Output is a DisplayPort/HDMI monitor. If silent, switch Audio > Audio Output to MacBook Pro Speakers or headphones.")
        }
        return lines.joined(separator: "\n")
    }

    // MARK: - NSWindowDelegate

    func window(
        _ window: NSWindow,
        willUseFullScreenPresentationOptions proposedOptions: NSApplication.PresentationOptions
    ) -> NSApplication.PresentationOptions {
        [.fullScreen, .autoHideMenuBar, .autoHideToolbar]
    }

    func windowWillEnterFullScreen(_ notification: Notification) {
        if inputController.isForwardingActive {
            inputController.releaseAll(reason: "fullscreen_transition")
        }
        chromeController.willEnterFullScreen()
    }

    func windowDidEnterFullScreen(_ notification: Notification) {
        chromeController.didEnterFullScreen()
        let isKey = window?.isKeyWindow ?? false
        inputController.setWindowFocused(isKey)
        updateWindowKeyState(isKey)
        if inputController.userControlEnabled || !chromeController.controlsVisible {
            window?.makeFirstResponder(videoCanvas)
        }
        window?.contentView?.layoutSubtreeIfNeeded()
        videoCanvas.refreshGeometryAndCursorPresentation(forceReapplyCursor: true)
    }

    func windowDidFailToEnterFullScreen(_ window: NSWindow) {
        chromeController.didFailToEnterFullScreen()
        window.contentView?.layoutSubtreeIfNeeded()
        videoCanvas.refreshGeometryAndCursorPresentation(forceReapplyCursor: true)
    }

    func windowWillExitFullScreen(_ notification: Notification) {
        if inputController.isForwardingActive {
            inputController.releaseAll(reason: "fullscreen_transition")
        }
        chromeController.willExitFullScreen()
    }

    func windowDidExitFullScreen(_ notification: Notification) {
        chromeController.didExitFullScreen()
        let isKey = window?.isKeyWindow ?? false
        inputController.setWindowFocused(isKey)
        updateWindowKeyState(isKey)
        window?.contentView?.layoutSubtreeIfNeeded()
        videoCanvas.refreshGeometryAndCursorPresentation(forceReapplyCursor: true)
    }

    func windowDidFailToExitFullScreen(_ window: NSWindow) {
        chromeController.didFailToExitFullScreen()
        window.contentView?.layoutSubtreeIfNeeded()
        videoCanvas.refreshGeometryAndCursorPresentation(forceReapplyCursor: true)
    }

    func windowDidBecomeKey(_ notification: Notification) {
        inputController.setWindowFocused(true)
        updateWindowKeyState(true)
    }

    func windowDidResignKey(_ notification: Notification) {
        inputController.setWindowFocused(false)
        updateWindowKeyState(false)
    }

    func windowWillClose(_ notification: Notification) {
        isWindowKeyActive = false
        cursorController.resetTransientState()
        videoCanvas.refreshCursorPresentation()
        inputController.releaseAll(reason: "disconnect")
        audioController.shutdown()
        stopActiveVideoSource()
        hostConnection.disconnect()
    }
}
