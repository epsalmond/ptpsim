import Foundation

func fallbackModelBindingShape(_ store: ConfigStore, model: String) -> String {
    let fallback: Bool? = store.isFallbackModel(model: model)
    switch fallback {
    case true?: return "baseline"
    case false?: return "specific"
    case nil: return "unknown"
    }
}

func readyReconnectBindingShape(
    _ store: ConfigStore, observation: ScanObservation, persistedScope: [KeyValue]
) -> [(String, Bool)] {
    switch store.recognizeReadyForReconnect(observation: observation, persistedScope: persistedScope) {
    case .noMatch: return []
    case let .candidate(candidate): return [(candidate.model, candidate.isFallback)]
    case let .disambiguate(candidates): return candidates.map { ($0.model, $0.isFallback) }
    }
}

final class ConnectionActivityObserverStub: ConnectionActivityObserver, @unchecked Sendable {
    func onActivity(event: ConnectionActivityEvent) {}
}

final class PtpExecutorTransportStub: PtpExecutorTransport, @unchecked Sendable {
    func reserveTransactionId() async throws -> UInt32 { 1 }
    func sendCommandFrame(frame: Data) async throws {}
    func nextCommandFrame() async throws -> Data { Data() }
    func nextEventFrame(eventCode: UInt16) async throws -> Data { Data() }
    func openChannel(role: SocketRole) async throws {}
    func closeCommandChannel(transportCloseFrame: Data?) async throws {}
    func reopenCommandSession() async throws -> PtpSessionOpenResult {
        PtpSessionOpenResult(transactionId: 1, responseCode: 0x2001, responseParams: [])
    }
    func sleep(ms: UInt32) async throws {}
}

func classifyFailure(_ kind: ExecutorStepFailureKind) -> Bool {
    switch kind {
    case .deadlineExceeded, .other:
        return false
    case .conditionRejected:
        return true
    }
}

func stepFailureContext(_ error: ExecutorError) -> [KeyValue] {
    guard case .StepFailed(step: _, kind: _, detail: _, context: let context) = error else {
        return []
    }
    return context
}

func activityRetryCount(_ event: ConnectionActivityEvent) -> UInt32 {
    switch event {
    case .started:
        return 0
    case let .retrying(_, _, retry):
        return retry.ordinal
    case let .succeeded(_, _, summary), let .cancelled(_, _, summary):
        return summary.retryCount
    case let .failed(_, _, summary, failure):
        return summary.retryCount + UInt32(failure.context.count)
    }
}

func activityRetryBindingShape() -> ConnectionActivityRetry {
    ConnectionActivityRetry(
        ordinal: 2,
        limit: 3,
        failure: ConnectionActivityFailure(kind: .conditionRejected, context: [])
    )
}

func retryBindingShape() -> Step {
    .retry(
        steps: [],
        whenFailure: .conditionRejected,
        onFailure: [],
        retryWhen: Predicate(field: "detail", op: .eq, value: "2"),
        maxAttempts: 2,
        retryDelayMs: 200,
        failureContext: ["detail"]
    )
}

final class PcssEstablishmentObserverStub: PcssEstablishmentObserver {
    func recordPcssEstablishmentProgress(event: PcssEstablishmentProgress) {
        switch event {
        case .discoveryAttemptStarted, .callbackReceived:
            return
        case .discoveryAttemptFinished(_, _, let outcome, let retry):
            let _: PcssDiscoveryAttemptOutcome = outcome
            let _: PcssDiscoveryRetryDisposition = retry
        case .callbackAccepted(let port), .commandOpened(let port):
            let _: UInt16 = port
        }
    }
}

func observeKnownAddressPcssBindingShape(
    _ store: ConfigStore, transport: any PcssExecutorTransport
) async throws -> PcssEstablishmentOutcome {
    try await runPcssKnownAddressEstablishmentObserved(
        store: store,
        model: "fixture",
        connection: "command",
        cameraIpv4: "192.0.2.44",
        callbackIpv4: "192.0.2.10",
        initiatorGuid: Data(repeating: 0, count: 16),
        friendlyName: "Fixture",
        transport: transport,
        progressObserver: PcssEstablishmentObserverStub()
    )
}

final class PcssAutoEstablishmentObserverStub: PcssAutoEstablishmentObserver {
    func recordPcssAutoEstablishmentProgress(
        phase: PcssAutoEstablishmentPhase, event: PcssEstablishmentProgress
    ) {
        switch phase {
        case .broadcast, .recoveryUnicast:
            PcssEstablishmentObserverStub().recordPcssEstablishmentProgress(event: event)
        }
    }
}

func observeAutoPcssBindingShape(
    _ store: ConfigStore, transport: any PcssExecutorTransport
) async throws -> PcssEstablishmentOutcome {
    let _: Data = try pcssAutoCallbackTerminator(store: store)
    return try await runPcssAutoEstablishmentObserved(
        store: store,
        broadcastIpv4: "192.0.2.255",
        callbackIpv4: "192.0.2.10",
        initiatorGuid: Data(repeating: 0, count: 16),
        friendlyName: "Fixture",
        transport: transport,
        progressObserver: PcssAutoEstablishmentObserverStub()
    )
}

func descriptorUnsupportedBindingShape(_ store: ConfigStore, mode: String?) -> Bool {
    store.descriptorUnsupported(
        connection: "legacy-app",
        mode: mode,
        prop: 0xdf00,
        observed: [PropObservation(code: 0x500e, value: 1)]
    )
}

func mediaFormatCategoryBindingShape(_ store: ConfigStore, code: UInt16) -> String? {
    guard let info: MediaFormatInfo = store.mediaFormat(code: code) else {
        return nil
    }
    switch info.category {
    case .raw: return "raw"
    case .heif: return "heif"
    case .jpeg: return "jpeg"
    case .movie: return "movie"
    case .other: return "other"
    }
}

func pcssRendezvousRecoveryBindingShape(_ store: ConfigStore, connection: String) -> Bool? {
    guard let info: PcssRendezvousInfo = store.pcssRendezvous(connection: connection) else {
        return nil
    }
    switch info.defaultDiscoveryTarget {
    case .subnetBroadcast, .explicitUnicast:
        return info.recoverEndpointByUnicast
    }
}
