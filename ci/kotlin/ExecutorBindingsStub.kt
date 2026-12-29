package ptpsim.ci

import dev.ptpsim.cameraprotocol.BleExecutorTransport
import dev.ptpsim.cameraprotocol.CccdMode
import dev.ptpsim.cameraprotocol.ConnectionActivityEvent
import dev.ptpsim.cameraprotocol.ConnectionActivityFailure
import dev.ptpsim.cameraprotocol.ConnectionActivityObserver
import dev.ptpsim.cameraprotocol.ConnectionActivityRetry
import dev.ptpsim.cameraprotocol.KeyValue
import dev.ptpsim.cameraprotocol.MediaFormatCategory
import dev.ptpsim.cameraprotocol.MediaFormatInfo
import dev.ptpsim.cameraprotocol.PcssDiscoveryTarget
import dev.ptpsim.cameraprotocol.PcssRendezvousInfo
import dev.ptpsim.cameraprotocol.ReadyReconnectRecognition
import dev.ptpsim.cameraprotocol.ScanObservation
import dev.ptpsim.cameraprotocol.ConfigStore
import dev.ptpsim.cameraprotocol.ExecutorException
import dev.ptpsim.cameraprotocol.ExecutorStepFailureKind
import dev.ptpsim.cameraprotocol.Predicate
import dev.ptpsim.cameraprotocol.PredicateOp
import dev.ptpsim.cameraprotocol.PropObservation
import dev.ptpsim.cameraprotocol.PtpIpFrameLengthException
import dev.ptpsim.cameraprotocol.PtpIpFramePrefix
import dev.ptpsim.cameraprotocol.PtpFraming
import dev.ptpsim.cameraprotocol.buildCommand
import dev.ptpsim.cameraprotocol.closePtpIpSession
import dev.ptpsim.cameraprotocol.inspectBufferedPtpIpFramePrefix
import dev.ptpsim.cameraprotocol.openPtpIpSession
import dev.ptpsim.cameraprotocol.PtpExecutorTransport
import dev.ptpsim.cameraprotocol.PtpSessionOpenResult
import dev.ptpsim.cameraprotocol.SocketRole
import dev.ptpsim.cameraprotocol.Step
import dev.ptpsim.cameraprotocol.StepObserver
import dev.ptpsim.cameraprotocol.StepReport
import java.io.File
import java.util.HexFormat
import kotlinx.coroutines.awaitCancellation
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout

fun fallbackModelBindingShape(store: ConfigStore, model: String): String {
    val fallback: Boolean? = store.isFallbackModel(model)
    return when (fallback) {
        true -> "baseline"
        false -> "specific"
        null -> "unknown"
    }
}

fun readyReconnectBindingShape(
    store: ConfigStore, observation: ScanObservation, persistedScope: List<KeyValue>,
): List<Pair<String, Boolean>> = when (
    val result = store.recognizeReadyForReconnect(observation, persistedScope)
) {
    is ReadyReconnectRecognition.NoMatch -> emptyList()
    is ReadyReconnectRecognition.Candidate ->
        listOf(result.candidate.model to result.candidate.isFallback)
    is ReadyReconnectRecognition.Disambiguate ->
        result.candidates.map { it.model to it.isFallback }
}

fun descriptorUnsupportedBindingShape(store: ConfigStore, mode: String?): Boolean =
    store.descriptorUnsupported(
        "legacy-app",
        mode,
        0xdf00u.toUShort(),
        listOf(PropObservation(0x500eu.toUShort(), 1L)),
    )

fun mediaFormatCategoryBindingShape(store: ConfigStore, code: UShort): String? {
    val info: MediaFormatInfo = store.mediaFormat(code) ?: return null
    return when (info.category) {
        MediaFormatCategory.RAW -> "raw"
        MediaFormatCategory.HEIF -> "heif"
        MediaFormatCategory.JPEG -> "jpeg"
        MediaFormatCategory.MOVIE -> "movie"
        MediaFormatCategory.OTHER -> "other"
    }
}

fun pcssRendezvousRecoveryBindingShape(store: ConfigStore, connection: String): Boolean? {
    val info: PcssRendezvousInfo = store.pcssRendezvous(connection) ?: return null
    return when (info.defaultDiscoveryTarget) {
        PcssDiscoveryTarget.SUBNET_BROADCAST,
        PcssDiscoveryTarget.EXPLICIT_UNICAST -> info.recoverEndpointByUnicast
    }
}

class ExecutorBindingsStub : BleExecutorTransport {
    override suspend fun connect() = Unit

    override suspend fun awaitDisconnect() = Unit

    override suspend fun requestMtu(mtu: UShort): UShort = mtu

    override suspend fun ensureServicesDiscovered() = Unit

    override suspend fun read(characteristic: String): ByteArray = byteArrayOf()

    override suspend fun peripheralName(): String = ""

    override suspend fun write(characteristic: String, value: ByteArray) = Unit

    override suspend fun writeWithNotificationFence(
        characteristic: String,
        value: ByteArray,
        notificationCharacteristic: String,
    ) = Unit

    override suspend fun subscribe(characteristic: String, mode: CccdMode) = Unit

    override suspend fun nextNotification(characteristic: String): ByteArray = byteArrayOf()

    override suspend fun sleep(ms: UInt) = Unit
}

class PtpExecutorTransportStub : PtpExecutorTransport {
    override suspend fun reserveTransactionId(): UInt = 1u

    override suspend fun sendCommandFrame(frame: ByteArray) = Unit

    override suspend fun nextCommandFrame(): ByteArray = byteArrayOf()

    override suspend fun nextEventFrame(eventCode: UShort): ByteArray = byteArrayOf()

    override suspend fun openChannel(role: SocketRole) = Unit

    override suspend fun closeCommandChannel(transportCloseFrame: ByteArray?) = Unit

    override suspend fun reopenCommandSession(): PtpSessionOpenResult =
        PtpSessionOpenResult(1u, 0x2001u.toUShort(), emptyList())

    override suspend fun sleep(ms: UInt) = Unit
}

class StepObserverStub : StepObserver {
    override fun onStep(report: StepReport) = Unit
}

class ConnectionActivityObserverStub : ConnectionActivityObserver {
    override fun onActivity(event: ConnectionActivityEvent) = Unit
}

fun stepFailureDetail(error: ExecutorException.StepFailed): String =
    "${error.kind}:${error.detail}:${error.context.size}"

fun classifyFailure(kind: ExecutorStepFailureKind): Boolean = when (kind) {
    ExecutorStepFailureKind.DEADLINE_EXCEEDED -> false
    ExecutorStepFailureKind.CONDITION_REJECTED -> true
    ExecutorStepFailureKind.OTHER -> false
}

fun activityRetryCount(event: ConnectionActivityEvent): UInt = when (event) {
    is ConnectionActivityEvent.Started -> 0u
    is ConnectionActivityEvent.Retrying -> event.retry.ordinal
    is ConnectionActivityEvent.Succeeded -> event.summary.retryCount
    is ConnectionActivityEvent.Failed ->
        event.summary.retryCount + event.failure.context.size.toUInt()
    is ConnectionActivityEvent.Cancelled -> event.summary.retryCount
}

fun activityRetryBindingShape(): ConnectionActivityRetry = ConnectionActivityRetry(
    ordinal = 2u,
    limit = 3u,
    failure = ConnectionActivityFailure(
        kind = ExecutorStepFailureKind.CONDITION_REJECTED,
        context = emptyList(),
    ),
)

fun retryBindingShape(): Step = Step.Retry(
    steps = emptyList(),
    whenFailure = ExecutorStepFailureKind.CONDITION_REJECTED,
    onFailure = emptyList(),
    retryWhen = Predicate("detail", PredicateOp.EQ, "2"),
    maxAttempts = 2u,
    retryDelayMs = 200u,
    failureContext = listOf("detail"),
)

private class SessionTransport(private val frames: List<ByteArray>) : PtpExecutorTransport {
    private val clockStarted = Channel<Unit>(1)
    private val clockCancelled = Channel<Unit>(1)

    var transactionId = 0u
        private set
    var nextFrame = 0
        private set

    override suspend fun reserveTransactionId(): UInt = ++transactionId
    override suspend fun sendCommandFrame(frame: ByteArray) {
        check(frames[nextFrame++].contentEquals(frame))
    }
    override suspend fun nextCommandFrame(): ByteArray {
        clockStarted.receive()
        return frames[nextFrame++]
    }
    override suspend fun nextEventFrame(eventCode: UShort): ByteArray = error("unexpected event read")
    override suspend fun openChannel(role: SocketRole) = error("unexpected channel open")
    override suspend fun closeCommandChannel(transportCloseFrame: ByteArray?) =
        error("unexpected socket close")
    override suspend fun reopenCommandSession(): PtpSessionOpenResult = error("unexpected reopen")
    override suspend fun sleep(ms: UInt) {
        try {
            clockStarted.send(Unit)
            awaitCancellation()
        } finally {
            clockCancelled.trySend(Unit).getOrThrow()
        }
    }

    suspend fun awaitClockCancellation() = clockCancelled.receive()
}

private fun checkPtpIpSession(root: File) = runBlocking {
    val fixtures = root.resolve("ci/kotlin")
    val frames = fixtures.resolve("compact-session-frames.txt").readLines()
        .filter { it.isNotBlank() && !it.startsWith("#") }
        .map(HexFormat.of()::parseHex)
    val transport = SessionTransport(frames)
    val manifest = fixtures.resolve("session-fixture.yaml").readText()
    ConfigStore.fromBundle(manifest, null).use { store ->
        withTimeout(5_000L) {
            val opened = openPtpIpSession(store, "command", transport)
            check(opened.txn == transport.transactionId)
            transport.awaitClockCancellation()
            val closed = closePtpIpSession(store, "command", transport)
            check(closed.txn == transport.transactionId && closed.txn > opened.txn)
            transport.awaitClockCancellation()
            check(transport.nextFrame == frames.size)
        }
    }
    println("Kotlin PTP/IP session lifecycle binding check passed")
}

fun main(args: Array<String>) {
    val prefix = inspectBufferedPtpIpFramePrefix(byteArrayOf()) as PtpIpFramePrefix.NeedMore
    val requiredBytes = prefix.requiredBytes.toInt()
    val command = buildCommand(PtpFraming.STANDARD, 0x1001u.toUShort(), 1u, emptyList())
    val ready = inspectBufferedPtpIpFramePrefix(command.copyOf(requiredBytes)) as PtpIpFramePrefix.Ready
    check(ready.totalBytes.toInt() == command.size)

    val invalidPrefix = ByteArray(requiredBytes) { 0xff.toByte() }
    val error = runCatching { inspectBufferedPtpIpFramePrefix(invalidPrefix) }.exceptionOrNull()
    check(error is PtpIpFrameLengthException.AboveMaximum && error.declared == UInt.MAX_VALUE)
    println("Kotlin stream frame prefix binding check passed")
    checkPtpIpSession(File(args.single()))
}
