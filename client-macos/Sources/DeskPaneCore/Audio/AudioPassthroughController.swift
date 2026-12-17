import AVFoundation
import CoreAudio
import Foundation
import os

/// Authorization status for macOS microphone / USB UAC audio capture access.
public enum AudioAuthorizationStatus: Equatable, Sendable {
    case notDetermined
    case authorized
    case denied
    case restricted
}

/// Injectable microphone permission provider for `AudioPassthroughController`.
public protocol AudioPermissionAuthorizing: AnyObject {
    func authorizationStatus() -> AudioAuthorizationStatus
    func requestAccess(completion: @escaping @Sendable (Bool) -> Void)
}

/// Default macOS implementation backed by `AVCaptureDevice` `.audio` authorization.
public final class SystemAudioPermissionAuthorizer: AudioPermissionAuthorizing {
    public init() {}

    public func authorizationStatus() -> AudioAuthorizationStatus {
        switch AVCaptureDevice.authorizationStatus(for: .audio) {
        case .authorized:
            return .authorized
        case .notDetermined:
            return .notDetermined
        case .denied:
            return .denied
        case .restricted:
            return .restricted
        @unknown default:
            return .denied
        }
    }

    public func requestAccess(completion: @escaping @Sendable (Bool) -> Void) {
        AVCaptureDevice.requestAccess(for: .audio) { granted in
            completion(granted)
        }
    }
}

/// High-level state of the DeskPane audio passthrough pipeline.
public enum AudioPassthroughState: Equatable, Sendable {
    case idle
    case off
    case pausedForNonCaptureSource
    case awaitingPermission
    case permissionDenied
    case waitingForInputDevice(String)
    case waitingForOutputDevice(String)
    case running(inputDeviceName: String, outputDeviceName: String, effectiveMuted: Bool)
    case error(String)

    public var isRunning: Bool {
        if case .running = self { return true }
        return false
    }

    public var isPermissionDenied: Bool {
        self == .permissionDenied
    }

    public var statusDescription: String {
        switch self {
        case .idle:
            return "Idle"
        case .off:
            return "Off"
        case .pausedForNonCaptureSource:
            return "Paused (No Capture Card)"
        case .awaitingPermission:
            return "Requesting Mic Access..."
        case .permissionDenied:
            return "Mic Permission Denied"
        case let .waitingForInputDevice(msg):
            return "Waiting Input (\(msg))"
        case let .waitingForOutputDevice(msg):
            return "Waiting Output (\(msg))"
        case let .running(inputName, outputName, muted):
            if muted {
                return "Muted (\(inputName) → \(outputName))"
            }
            return "\(inputName) → \(outputName)"
        case let .error(msg):
            return "Error: \(msg)"
        }
    }
}

/// Snapshot of currently visible CoreAudio devices for UI menus.
public struct AudioDeviceListSnapshot: Equatable, Sendable {
    public let inputs: [AudioDeviceDescriptor]
    public let outputs: [AudioDeviceDescriptor]
    public let defaultOutputDeviceID: AudioDeviceID?

    public var defaultOutputDevice: AudioDeviceDescriptor? {
        guard let defaultOutputDeviceID else { return nil }
        return outputs.first(where: { $0.id == defaultOutputDeviceID })
    }

    public init(
        inputs: [AudioDeviceDescriptor] = [],
        outputs: [AudioDeviceDescriptor] = [],
        defaultOutputDeviceID: AudioDeviceID? = nil
    ) {
        self.inputs = inputs
        self.outputs = outputs
        self.defaultOutputDeviceID = defaultOutputDeviceID
    }
}

/// Coordinates audio preferences, microphone permissions, CoreAudio device matching,
/// window-inactive soft mute, and `AudioPassthroughEngine` lifecycle without touching video capture.
public final class AudioPassthroughController {
    private static let logger = Logger(subsystem: "com.deskpane.client", category: "AudioPassthroughController")

    private let engine: AudioPassthroughEngine
    private let deviceProvider: AudioDeviceProviding
    private let permissionAuthorizer: AudioPermissionAuthorizing
    /// GPUI imports legacy preferences once and owns per-host persistence.
    private let hostManagedPreferences: Bool
    private let preferencesStore: AudioPreferencesStore
    private let preferredIOBufferFrames: UInt32
    private let targetBufferLatencyMs: Double

    private let stateLock = NSLock()
    private let reconcileLock = NSRecursiveLock()
    private let controlQueue = DispatchQueue(
        label: "com.deskpane.audio.controller",
        qos: .userInitiated
    )

    private var _preferences: AudioPreferences
    private var _state: AudioPassthroughState = .idle
    private var _deviceSnapshot = AudioDeviceListSnapshot()
    private var _activeVideoDevice: VideoDeviceDescriptor?
    private var _isWindowActive: Bool = true
    private var _isRequestingPermission: Bool = false
    private var _isShutdown: Bool = false
    private var _onStateChange: ((AudioPassthroughState) -> Void)?
    private var _onDevicesChange: ((AudioDeviceListSnapshot) -> Void)?

    public init(
        engine: AudioPassthroughEngine = CoreAudioAUHALEngine(),
        deviceProvider: AudioDeviceProviding = CoreAudioDeviceEnumerator(),
        permissionAuthorizer: AudioPermissionAuthorizing = SystemAudioPermissionAuthorizer(),
        preferencesStore: AudioPreferencesStore = AudioPreferencesStore(),
        hostManagedPreferences: Bool = false,
        preferredIOBufferFrames: UInt32 = 128,
        targetBufferLatencyMs: Double = 12.0
    ) {
        self.engine = engine
        self.deviceProvider = deviceProvider
        self.permissionAuthorizer = permissionAuthorizer
        self.hostManagedPreferences = hostManagedPreferences
        self.preferencesStore = preferencesStore
        self.preferredIOBufferFrames = preferredIOBufferFrames
        self.targetBufferLatencyMs = targetBufferLatencyMs
        self._preferences = preferencesStore.load()

        self.engine.volume = self._preferences.volume
        self.engine.isMuted = self._preferences.isMuted

        self.engine.onHardwareChange = { [weak self] event in
            self?.handleHardwareChange(event)
        }
        self.engine.onEngineError = { [weak self] message in
            self?.handleEngineError(message)
        }
        self.engine.startHardwareMonitoring()
        refreshDevicesSnapshot()
    }

    deinit {
        // Strictly synchronous teardown with zero `[weak self]` / `objc_initWeak`.
        teardownSynchronously()
    }

    // MARK: - Observable Properties

    public var preferences: AudioPreferences {
        stateLock.lock()
        defer { stateLock.unlock() }
        return _preferences
    }

    public var state: AudioPassthroughState {
        stateLock.lock()
        defer { stateLock.unlock() }
        return _state
    }

    public var deviceSnapshot: AudioDeviceListSnapshot {
        stateLock.lock()
        defer { stateLock.unlock() }
        return _deviceSnapshot
    }

    public var effectiveMuted: Bool {
        stateLock.lock()
        defer { stateLock.unlock() }
        return computeEffectiveMutedLocked()
    }

    public var onStateChange: ((AudioPassthroughState) -> Void)? {
        get {
            stateLock.lock()
            defer { stateLock.unlock() }
            return _onStateChange
        }
        set {
            stateLock.lock()
            _onStateChange = newValue
            stateLock.unlock()
        }
    }

    public var onDevicesChange: ((AudioDeviceListSnapshot) -> Void)? {
        get {
            stateLock.lock()
            defer { stateLock.unlock() }
            return _onDevicesChange
        }
        set {
            stateLock.lock()
            _onDevicesChange = newValue
            stateLock.unlock()
        }
    }

    public func currentTelemetry() -> AudioEngineTelemetry? {
        engine.currentTelemetry()
    }

    // MARK: - User & Lifecycle Controls

    /// Updates the currently active video device (e.g. capture card, built-in camera, or test pattern).
    public func setActiveVideoDevice(_ videoDevice: VideoDeviceDescriptor?) {
        stateLock.lock()
        guard !_isShutdown else {
            stateLock.unlock()
            return
        }
        _activeVideoDevice = videoDevice
        stateLock.unlock()
        reconcile()
    }

    /// Updates window activation state so `muteWhenWindowInactive` applies a click-free soft mute.
    public func setWindowActive(_ isActive: Bool) {
        let shouldApplyMute: Bool
        let nextEffectiveMuted: Bool
        stateLock.lock()
        guard !_isShutdown else {
            stateLock.unlock()
            return
        }
        let oldEffective = computeEffectiveMutedLocked()
        _isWindowActive = isActive
        nextEffectiveMuted = computeEffectiveMutedLocked()
        shouldApplyMute = (oldEffective != nextEffectiveMuted)
        let nextState = updatedRunningStateMutedLocked(effectiveMuted: nextEffectiveMuted)
        stateLock.unlock()

        if shouldApplyMute {
            engine.isMuted = nextEffectiveMuted
            if let nextState {
                setState(nextState)
            }
        }
    }

    public func setMuted(_ muted: Bool) {
        let nextEffectiveMuted: Bool
        let prefsToSave: AudioPreferences
        let shouldReconcileForRetry: Bool
        stateLock.lock()
        guard !_isShutdown else {
            stateLock.unlock()
            return
        }
        _preferences.isMuted = muted
        prefsToSave = _preferences
        nextEffectiveMuted = computeEffectiveMutedLocked()
        shouldReconcileForRetry = !muted && (_state == .permissionDenied || !_state.isRunning)
        let nextRunningState = updatedRunningStateMutedLocked(effectiveMuted: nextEffectiveMuted)
        stateLock.unlock()

        persistPreferences(prefsToSave)
        engine.isMuted = nextEffectiveMuted
        if let nextRunningState {
            setState(nextRunningState)
        }
        if shouldReconcileForRetry {
            reconcile()
        }
    }

    public func toggleMuted() {
        setMuted(!preferences.isMuted)
    }

    public func setVolume(_ volume: Float) {
        let clamped = volume.isFinite ? max(0.0, min(1.0, volume)) : 0.0
        let prefsToSave: AudioPreferences
        stateLock.lock()
        guard !_isShutdown else {
            stateLock.unlock()
            return
        }
        _preferences.volume = clamped
        prefsToSave = _preferences
        stateLock.unlock()

        persistPreferences(prefsToSave)
        engine.volume = clamped
    }

    public func setInputSelection(_ selection: AudioInputSelection) {
        let prefsToSave: AudioPreferences
        stateLock.lock()
        guard !_isShutdown else {
            stateLock.unlock()
            return
        }
        _preferences.inputSelection = selection
        prefsToSave = _preferences
        stateLock.unlock()

        persistPreferences(prefsToSave)
        reconcile()
    }

    public func setOutputSelection(_ selection: AudioOutputSelection) {
        let prefsToSave: AudioPreferences
        stateLock.lock()
        guard !_isShutdown else {
            stateLock.unlock()
            return
        }
        _preferences.outputSelection = selection
        prefsToSave = _preferences
        stateLock.unlock()

        persistPreferences(prefsToSave)
        reconcile()
    }

    public func setMuteWhenWindowInactive(_ enabled: Bool) {
        let prefsToSave: AudioPreferences
        let nextEffectiveMuted: Bool
        let runningStateUpdate: AudioPassthroughState?
        stateLock.lock()
        guard !_isShutdown else {
            stateLock.unlock()
            return
        }
        _preferences.muteWhenWindowInactive = enabled
        prefsToSave = _preferences
        nextEffectiveMuted = computeEffectiveMutedLocked()
        runningStateUpdate = updatedRunningStateMutedLocked(effectiveMuted: nextEffectiveMuted)
        stateLock.unlock()

        persistPreferences(prefsToSave)
        engine.isMuted = nextEffectiveMuted
        if let runningStateUpdate {
            setState(runningStateUpdate)
        }
    }

    /// Re-checks CoreAudio device list and authorization status (e.g. after user grants mic permission).
    public func retryAuthorization() {
        reconcile()
    }

    /// Refreshes available input/output devices from CoreAudio and reconciles active routing.
    public func refreshDevices() {
        reconcile()
    }

    /// Cleanly stops audio streams and unregisters hardware monitors. Safe to call multiple times.
    public func shutdown() {
        teardownSynchronously()
    }

    // MARK: - Core Reconciliation

    private func handleHardwareChange(_ event: AudioHardwareChangeEvent) {
        Self.logger.info("CoreAudio hardware event: \(String(describing: event), privacy: .public)")
        controlQueue.async { [weak self] in
            self?.reconcile()
        }
    }

    private func handleEngineError(_ message: String) {
        Self.logger.error("Audio engine error: \(message, privacy: .public)")
        engine.stop()
        setState(.error(message))
    }

    @discardableResult
    private func refreshDevicesSnapshot() -> AudioDeviceListSnapshot {
        let snapshot = AudioDeviceListSnapshot(
            inputs: deviceProvider.inputDevices(),
            outputs: deviceProvider.outputDevices(),
            defaultOutputDeviceID: deviceProvider.defaultOutputDeviceID()
        )
        let callback: ((AudioDeviceListSnapshot) -> Void)?
        stateLock.lock()
        if _deviceSnapshot != snapshot {
            _deviceSnapshot = snapshot
            callback = _onDevicesChange
        } else {
            callback = nil
        }
        stateLock.unlock()
        callback?(snapshot)
        return snapshot
    }

    public func reconcile() {
        reconcileLock.lock()
        defer { reconcileLock.unlock() }

        stateLock.lock()
        if _isShutdown {
            stateLock.unlock()
            return
        }
        let prefs = _preferences
        let videoDevice = _activeVideoDevice
        let effectiveMutedNow = computeEffectiveMutedLocked()
        stateLock.unlock()

        let snapshot = refreshDevicesSnapshot()

        // A manually selected capture input must not play over network audio
        // or remain active while waiting for a missing capture device.
        if hostManagedPreferences && (videoDevice == nil || videoDevice?.kind == .network) {
            engine.stop()
            setState(.pausedForNonCaptureSource)
            return
        }

        // 1. Resolve input device according to preference & active video source.
        let matchResult = AudioDeviceMatcher.matchInput(
            selection: prefs.inputSelection,
            activeVideoDevice: videoDevice,
            availableInputs: snapshot.inputs
        )

        let inputDevice: AudioDeviceDescriptor
        switch matchResult {
        case .disabled:
            engine.stop()
            setState(.off)
            return

        case .pausedNonCaptureVideoSource:
            engine.stop()
            setState(.pausedForNonCaptureSource)
            return

        case .noMatchingDevice:
            engine.stop()
            let label: String
            switch prefs.inputSelection {
            case .auto:
                label = videoDevice?.name ?? "Capture Card"
            case let .device(uid):
                label = uid
            case .off:
                label = "Off"
            }
            setState(.waitingForInputDevice(label))
            return

        case let .matched(device, _):
            inputDevice = device
        }

        // 2. Resolve output device (System Default or manual selection).
        guard let outputDevice = AudioDeviceMatcher.resolveOutput(
            selection: prefs.outputSelection,
            availableOutputs: snapshot.outputs,
            defaultOutputDeviceID: snapshot.defaultOutputDeviceID
        ) else {
            engine.stop()
            let label: String
            switch prefs.outputSelection {
            case .systemDefault:
                label = "System Default"
            case let .device(uid):
                label = uid
            }
            setState(.waitingForOutputDevice(label))
            return
        }

        // 3. Check macOS audio capture permission on demand (never affects video or input control).
        let authStatus = permissionAuthorizer.authorizationStatus()
        switch authStatus {
        case .denied, .restricted:
            engine.stop()
            setState(.permissionDenied)
            return

        case .notDetermined:
            engine.stop()
            setState(.awaitingPermission)

            let shouldRequest: Bool
            stateLock.lock()
            if !_isRequestingPermission && !_isShutdown {
                _isRequestingPermission = true
                shouldRequest = true
            } else {
                shouldRequest = false
            }
            stateLock.unlock()

            if shouldRequest {
                permissionAuthorizer.requestAccess { [weak self] granted in
                    guard let self else { return }
                    self.stateLock.lock()
                    self._isRequestingPermission = false
                    let isDown = self._isShutdown
                    self.stateLock.unlock()
                    guard !isDown else { return }

                    if granted {
                        self.reconcile()
                    } else {
                        self.engine.stop()
                        self.setState(.permissionDenied)
                    }
                }
            }
            return

        case .authorized:
            break
        }

        // 4. Start or retain AUHAL passthrough stream.
        let desiredConfig = AudioEngineConfiguration(
            inputDeviceID: inputDevice.id,
            outputDeviceID: outputDevice.id,
            preferredIOBufferFrames: preferredIOBufferFrames,
            targetBufferLatencyMs: targetBufferLatencyMs
        )

        engine.volume = prefs.volume
        engine.isMuted = effectiveMutedNow

        if engine.isRunning && engine.activeConfiguration == desiredConfig {
            setState(
                .running(
                    inputDeviceName: inputDevice.name,
                    outputDeviceName: outputDevice.name,
                    effectiveMuted: effectiveMutedNow
                )
            )
            return
        }

        do {
            try engine.start(configuration: desiredConfig)
            setState(
                .running(
                    inputDeviceName: inputDevice.name,
                    outputDeviceName: outputDevice.name,
                    effectiveMuted: effectiveMutedNow
                )
            )
        } catch {
            engine.stop()
            Self.logger.error("Failed to start audio passthrough: \(error.localizedDescription, privacy: .public)")
            setState(.error(error.localizedDescription))
        }
    }

    // MARK: - Private Helpers

    private func computeEffectiveMutedLocked() -> Bool {
        _preferences.isMuted || (_preferences.muteWhenWindowInactive && !_isWindowActive)
    }

    private func updatedRunningStateMutedLocked(effectiveMuted: Bool) -> AudioPassthroughState? {
        if case let .running(inputName, outputName, _) = _state {
            return .running(
                inputDeviceName: inputName,
                outputDeviceName: outputName,
                effectiveMuted: effectiveMuted
            )
        }
        return nil
    }

    private func setState(_ newState: AudioPassthroughState) {
        let callback: ((AudioPassthroughState) -> Void)?
        stateLock.lock()
        if _state != newState {
            _state = newState
            callback = _onStateChange
        } else {
            callback = nil
        }
        stateLock.unlock()
        callback?(newState)
    }

    private func persistPreferences(_ prefs: AudioPreferences) {
        guard !hostManagedPreferences else { return }
        do {
            try preferencesStore.save(prefs)
        } catch {
            Self.logger.error("Failed to save audio preferences: \(error.localizedDescription, privacy: .public)")
        }
    }

    private func teardownSynchronously() {
        reconcileLock.lock()
        defer { reconcileLock.unlock() }

        stateLock.lock()
        _isShutdown = true
        _onStateChange = nil
        _onDevicesChange = nil
        stateLock.unlock()

        engine.onHardwareChange = nil
        engine.onEngineError = nil
        engine.stopHardwareMonitoring()
        engine.stop()
    }
}
