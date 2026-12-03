package network.rings.ffi

import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFailsWith

/** A fresh storage directory for one fixture provider. */
private fun fixtureStorage(): String =
    java.nio.file.Files.createTempDirectory("rings-ffi-kotlin").toString()

class RingsTest {
    @Test
    fun providerCreationSurfacesSignerFailure() {
        val library = requireNotNull(System.getProperty("rings.fake.library"))
        val runtime = RingsRuntime.load(library)
        val failure = assertFailsWith<RingsFfiException> {
            runtime.createProvider("fixture-create-failure", fixtureStorage(), RingsSigner {
                error("fixture signer failure")
            })
        }

        assertEquals("fixture signer failure", failure.cause?.message)
    }

    @Test
    fun actualRustAbiLoadsResolvesSymbolsAndInitializesLogging() {
        val library = System.getProperty("rings.actual.library")
        if (library == null) {
            if (System.getProperty("rings.require.actual.library") == "1") {
                error("RINGS_FFI_REQUIRE_LIBRARY=1 but RINGS_FFI_LIBRARY is not set")
            }
            return
        }

        RingsRuntime.load(library).initializeLogging()
    }

    @Test
    fun twoProvidersRetainDistinctCallbacksAndFreeResponses() {
        val library = requireNotNull(System.getProperty("rings.fake.library"))
        val runtime = RingsRuntime.load(library)
        runtime.initializeLogging()
        runtime.createProvider(
            "fixture-one",
            fixtureStorage(),
            RingsSigner { ByteArray(RINGS_SIGNATURE_LENGTH) { 1 } },
        )
            .use { first ->
                runtime.createProvider(
                    "fixture-two",
                    fixtureStorage(),
                    RingsSigner { ByteArray(RINGS_SIGNATURE_LENGTH) { 2 } },
                ).use { second ->
                    first.listen()
                    second.listen()
                    assertEquals("{\"ok\":true}", first.request("nodeInfo", "{}"))
                    assertEquals("{\"byte\":1}", first.request("signerByte", "{}"))
                    assertEquals("{\"byte\":2}", second.request("signerByte", "{}"))
                    assertEquals("fixture-one", first.nodeDid())
                    assertEquals("fixture-two", second.nodeDid())
                    first.connectTo(second, timeoutMillis = 250, pollMillis = 10)
                    assertEquals(true, first.peerIsConnected("fixture-two"))
                    assertEquals(true, second.peerIsConnected("fixture-one"))
                    assertEquals(
                        "fixture-transaction",
                        first.sendE2eHandshake("fixture-two"),
                    )
                    val stream = first.sendE2eMessage(
                        "fixture-two",
                        "fixture-public-key",
                        "fixture-body".encodeToByteArray(),
                    )
                    assertEquals("fixture-stream", stream)
                    val frames = second.waitForE2eStream(
                        stream,
                        timeoutMillis = 250,
                        pollMillis = 10,
                    )
                    assertEquals(1, frames.size)
                    assertEquals(
                        "Zml4dHVyZS1ib2R5",
                        frames.single().string("plaintext"),
                    )
                    val handshake = second.waitForE2eEvent(timeoutMillis = 250, pollMillis = 10) {
                        it.stringOrNull("kind") == "handshakeRequest"
                    }
                    assertEquals(null, handshake.stringOrNull("plaintext"))
                    assertEquals(null, handshake.stringOrNull("stream_id"))
                    assertFailsWith<RingsFfiException> {
                        handshake.string("plaintext")
                    }
                }
            }
    }
}
