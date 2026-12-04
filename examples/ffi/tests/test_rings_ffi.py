import base64
import importlib.util
import os
from pathlib import Path
import sys

import pytest
from web3 import Web3

REPO_ROOT = Path(__file__).resolve().parents[3]
RINGS_PY = REPO_ROOT / "examples" / "ffi" / "rings.py"


def load_example_module():
    spec = importlib.util.spec_from_file_location("rings_ffi_example", RINGS_PY)
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


def require_built_library(module):
    library_path = module.default_library_path()
    if library_path.exists():
        return library_path
    if os.environ.get("RINGS_FFI_REQUIRE_LIBRARY") == "1":
        pytest.fail(f"built FFI library not found: {library_path}")
    pytest.skip(f"built FFI library not found: {library_path}")


def test_import_has_no_header_or_dlopen_side_effects():
    module = load_example_module()

    assert module.DEFAULT_HEADER_PATH == REPO_ROOT / "crates" / "node" / "include" / "rings.h"
    assert module.default_library_path("target/debug", "Linux").as_posix().endswith(
        "target/debug/librings_node.so"
    )


def test_default_library_path_honors_cargo_target_dir(monkeypatch):
    module = load_example_module()

    monkeypatch.setenv("CARGO_TARGET_DIR", "/tmp/rings-target")

    assert module.default_library_path(system="Linux") == Path(
        "/tmp/rings-target/debug/librings_node.so"
    )


def test_default_library_path_prefers_existing_target_triple(monkeypatch, tmp_path):
    module = load_example_module()
    library_path = tmp_path / "x86_64-unknown-linux-gnu" / "debug" / "librings_node.so"
    library_path.parent.mkdir(parents=True)
    library_path.write_bytes(b"")

    monkeypatch.setenv("CARGO_TARGET_DIR", str(tmp_path))
    monkeypatch.setenv("CARGO_BUILD_TARGET", "x86_64-unknown-linux-gnu")

    assert module.default_library_path(system="Linux") == library_path


@pytest.mark.parametrize(
    ("system", "extension"),
    [("Linux", "so"), ("Darwin", "dylib"), ("Windows", "dll")],
)
def test_library_extension_matches_platform(system, extension):
    module = load_example_module()

    assert module.library_extension(system) == extension


def test_header_loads_from_crate_owned_path():
    module = load_example_module()

    header = module.read_header()
    assert "rings_node_new_provider_with_callback" in header
    assert "rings_node_new_provider_with_serialized_config" in header
    assert "char *rings_node_request" in header
    assert "rings_node_string_free" in header
    assert "rings_node_provider_destroy" in header

    ffi = module.build_ffi()
    assert ffi.typeof("struct ProviderHandle *")


def test_signer_writes_a_65_byte_signature():
    module = load_example_module()
    ffi = module.build_ffi()
    account = Web3().eth.account.create()
    signer = module.gen_signer(ffi, account)
    output = ffi.new("char[]", module.MAX_SIGNATURE_LEN)

    written = signer(ffi.new("char[]", b"rings ffi test"), output, module.MAX_SIGNATURE_LEN)

    assert written == module.SIGNATURE_LEN
    signature = bytes(ffi.buffer(output, written))
    assert len(signature) == module.SIGNATURE_LEN
    assert any(signature)


def test_request_reports_null_ffi_return_as_runtime_error():
    module = load_example_module()
    ffi = module.build_ffi()

    class Rings:
        def rings_node_request(self, provider, method, data):
            return ffi.NULL

    runtime = module.FfiRuntime(ffi=ffi, rings=Rings())

    with pytest.raises(RuntimeError, match=r"rings request 'nodeInfo' failed"):
        module.request(runtime, ffi.NULL, "nodeInfo", {})


def test_request_frees_non_null_ffi_return():
    module = load_example_module()
    ffi = module.build_ffi()

    class Rings:
        def __init__(self):
            self.response = ffi.new("char[]", b'{"ok":true}')
            self.freed = []

        def rings_node_request(self, provider, method, data):
            return self.response

        def rings_node_string_free(self, value):
            self.freed.append(ffi.string(value))

    rings = Rings()
    runtime = module.FfiRuntime(ffi=ffi, rings=rings)

    assert module.request(runtime, ffi.NULL, "nodeInfo", {}) == b'{"ok":true}'
    assert rings.freed == [b'{"ok":true}']


def test_create_provider_reports_null_provider_ptr_as_runtime_error():
    module = load_example_module()
    ffi = module.build_ffi()

    class Rings:
        Error = 3

        def __init__(self):
            self.log_levels = []

        def rings_node_init_logging(self, level):
            self.log_levels.append(level)

        def rings_node_new_provider_with_callback(
            self,
            network_id,
            ice_server,
            stabilize_interval,
            account,
            account_type,
            storage_path,
            signer,
        ):
            return ffi.NULL

        def rings_node_listen(self, provider):
            pass

    rings = Rings()
    runtime = module.FfiRuntime(ffi=ffi, rings=rings)
    account = Web3().eth.account.create()

    with pytest.raises(RuntimeError, match="rings provider creation failed"):
        module.create_provider(runtime, account, "unused")
    assert rings.log_levels == [rings.Error]


def test_connect_providers_drives_continuation_steps_to_completion():
    import json

    module = load_example_module()
    ffi = module.build_ffi()

    class MultiStepRings:
        def __init__(self):
            self.calls = []
            self.buffers = []
            self.connected = {"a": False, "b": False}

        def _ret(self, obj):
            buf = ffi.new("char[]", json.dumps(obj).encode("utf-8"))
            self.buffers.append(buf)
            return buf

        def rings_node_request(self, provider, method_ptr, data_ptr):
            who = "a" if int(ffi.cast("uintptr_t", provider)) == 1 else "b"
            method = ffi.string(method_ptr).decode("utf-8")
            params = json.loads(ffi.string(data_ptr).decode("utf-8"))
            self.calls.append((who, method, params))
            if method == "nodeDid":
                return self._ret({"did": f"did-{who}"})
            if method == "createOffer":
                return self._ret({"offer": "offer-chunk-0"})
            if method == "answerOffer":
                offer = params["offer"]
                if offer == "offer-chunk-0":
                    return self._ret({"answer": "ack-0"})
                if offer == "offer-chunk-1":
                    self.connected[who] = True
                    return self._ret({"answer": "answer-final"})
                raise AssertionError(f"unexpected offer {offer}")
            if method == "acceptAnswer":
                ans = params["answer"]
                if ans == "ack-0":
                    return self._ret({"next_offer": "offer-chunk-1"})
                if ans == "answer-final":
                    self.connected[who] = True
                    return self._ret({})
                raise AssertionError(f"unexpected answer {ans}")
            if method == "listPeers":
                peer_did = "did-b" if who == "a" else "did-a"
                peers = [{"did": peer_did, "state": "Connected"}] if self.connected[who] else []
                return self._ret({"peers": peers})
            raise AssertionError(f"unexpected method {method}")

        def rings_node_string_free(self, _value):
            pass

    rings = MultiStepRings()
    runtime = module.FfiRuntime(ffi=ffi, rings=rings)
    p_a = ffi.cast("struct ProviderHandle *", 1)
    p_b = ffi.cast("struct ProviderHandle *", 2)
    module.connect_providers(runtime, p_a, p_b, timeout_seconds=1.0)
    assert rings.connected == {"a": True, "b": True}
    methods = [(who, m) for who, m, _ in rings.calls if m in ("createOffer", "answerOffer", "acceptAnswer")]
    assert methods == [
        ("a", "createOffer"),
        ("b", "answerOffer"),
        ("a", "acceptAnswer"),
        ("b", "answerOffer"),
        ("a", "acceptAnswer"),
    ]


@pytest.fixture(scope="module")
def ffi_runtime():
    module = load_example_module()
    library_path = require_built_library(module)
    return module, module.load_runtime(library_path=library_path)


def test_provider_node_info_round_trip(ffi_runtime, tmp_path):
    module, runtime = ffi_runtime
    account = Web3().eth.account.create()
    provider = module.create_provider(runtime, account, str(tmp_path))

    try:
        result = module.request_json(runtime, provider, "nodeInfo", {})
    finally:
        module.destroy_provider(runtime, provider)

    assert isinstance(result, dict)
    assert result


def test_create_offer_exercises_ffi_request_path(ffi_runtime, tmp_path):
    module, runtime = ffi_runtime
    account = Web3().eth.account.create()
    provider = module.create_provider(runtime, account, str(tmp_path))

    try:
        result = module.request_json(
            runtime,
            provider,
            "createOffer",
            {"did": "0x11E807fcc88dD319270493fB2e822e388Fe36ab0"},
        )
    finally:
        module.destroy_provider(runtime, provider)

    assert isinstance(result, dict)
    assert isinstance(result.get("offer"), str)
    assert result["offer"]


def test_two_ffi_providers_connect_with_offer_answer(ffi_runtime, tmp_path):
    module, runtime = ffi_runtime
    provider_a = module.create_provider(
        runtime, Web3().eth.account.create(), str(tmp_path / "a")
    )
    provider_b = module.create_provider(
        runtime, Web3().eth.account.create(), str(tmp_path / "b")
    )
    try:
        did_a = module.node_did(runtime, provider_a)
        did_b = module.node_did(runtime, provider_b)

        module.connect_providers(runtime, provider_a, provider_b)

        assert module.peer_is_connected(runtime, provider_a, did_b)
        assert module.peer_is_connected(runtime, provider_b, did_a)
    finally:
        module.destroy_provider(runtime, provider_a)
        module.destroy_provider(runtime, provider_b)


def test_two_ffi_providers_exchange_e2e_handshake_and_stream_frames(ffi_runtime, tmp_path):
    module, runtime = ffi_runtime
    provider_a = module.create_provider(
        runtime, Web3().eth.account.create(), str(tmp_path / "a")
    )
    provider_b = module.create_provider(
        runtime, Web3().eth.account.create(), str(tmp_path / "b")
    )
    try:
        did_a = module.node_did(runtime, provider_a)
        did_b = module.node_did(runtime, provider_b)

        module.connect_providers(runtime, provider_a, provider_b)
        module.send_e2e_handshake(runtime, provider_a, did_b)

        request = module.wait_for_e2e_event(
            runtime,
            provider_b,
            lambda event: event.get("kind") == "handshakeRequest"
            and event.get("from") == did_a,
        )
        response = module.wait_for_e2e_event(
            runtime,
            provider_a,
            lambda event: event.get("kind") == "handshakeResponse"
            and event.get("from") == did_b,
        )

        assert request["public_key"]
        assert response["public_key"]

        stream_id = module.send_e2e_message(
            runtime,
            provider_a,
            did_b,
            response["public_key"],
            b"ffi e2e encrypted stream body",
            max_plaintext_frame_len=8,
        )
        frames = module.wait_for_e2e_stream(runtime, provider_b, stream_id)
        ordered = sorted(frames, key=lambda frame: frame["sequence"])
        sequences = [frame["sequence"] for frame in ordered]

        assert len(frames) > 1
        assert sequences == list(range(len(frames)))
        assert sum(1 for frame in frames if frame["is_final"]) == 1
        assert all(frame["from"] == did_a for frame in frames)
        assert all(frame["recipient_public_key"] == response["public_key"] for frame in frames)
        assert all(frame["ciphertext_blocks"] > 0 for frame in frames)
        assert (
            b"".join(base64.b64decode(frame["plaintext"]) for frame in ordered)
            == b"ffi e2e encrypted stream body"
        )
    finally:
        module.destroy_provider(runtime, provider_a)
        module.destroy_provider(runtime, provider_b)
