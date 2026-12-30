import gc
import json
import threading

import pytest

import byteseek


@pytest.mark.parametrize(
    ("document", "message"),
    [
        ("[1,]", "trailing comma at line 1 column 4"),
        ('{"a":1,}', "trailing comma at line 1 column 8"),
        (
            '"a\x00b"',
            "control character (\\u0000-\\u001F) found while parsing a string at line 1 column 3",
        ),
        (r'"\ud800"', "unexpected end of hex escape at line 1 column 8"),
    ],
)
def test_errors_keep_legacy_serde_wording(document: str, message: str) -> None:
    with pytest.raises(byteseek.SearchError) as raised:
        byteseek.loads(document, "json")
    assert str(raised.value) == f"not valid JSON: {message}"


def test_process_cache_survives_calls_and_evicts() -> None:
    document = json.dumps(
        {f"key_{index}": index for index in range(5000)}, separators=(",", ":")
    ).encode()
    expected = json.loads(document)
    for _ in range(3):
        assert byteseek.loads(document, "json") == expected


def test_short_keys_are_shared_across_objects() -> None:
    document = json.dumps(
        [{"version": index, "license": "MIT"} for index in range(1000)],
        separators=(",", ":"),
    ).encode()
    objects = byteseek.loads(document, "json")
    version_keys = [next(key for key in obj if key == "version") for obj in objects]
    license_keys = [next(key for key in obj if key == "license") for obj in objects]
    assert all(key is version_keys[0] for key in version_keys)
    assert all(key is license_keys[0] for key in license_keys)


def test_finalizer_can_reenter_during_parse() -> None:
    old_threshold = gc.get_threshold()
    active = threading.local()
    reentered = threading.Event()

    class Reentrant:
        def __del__(self) -> None:
            if getattr(active, "value", False):
                reentered.set()
                byteseek.loads(b'{"nested":[1,2,3]}', "json")

    document = json.dumps(
        [{"key": "value", "index": index} for index in range(100)], separators=(",", ":")
    ).encode()
    expected = json.loads(document)
    for _ in range(20):
        reentered.clear()
        obj = Reentrant()
        obj.cycle = obj
        del obj
        gc.set_threshold(1, 1, 1)
        try:
            active.value = True
            try:
                actual = byteseek.loads(document, "json")
            finally:
                active.value = False
            gc.collect()
        finally:
            active.value = False
            gc.set_threshold(*old_threshold)
        if reentered.is_set():
            assert actual == expected
            return
    raise AssertionError("the finalizer did not run during a parse")


def test_threads_parse_with_shared_cache() -> None:
    document = json.dumps(
        {f"key_{index}": index for index in range(5000)}, separators=(",", ":")
    ).encode()
    expected = json.loads(document)
    barrier = threading.Barrier(3)

    def parse() -> None:
        barrier.wait()
        for _ in range(3):
            assert byteseek.loads(document, "json") == expected

    threads = [threading.Thread(target=parse) for _ in range(2)]
    for thread in threads:
        thread.start()
    barrier.wait()
    for thread in threads:
        thread.join(timeout=30)
        assert not thread.is_alive()


def test_yaml_and_toml_keys_are_shared() -> None:
    yaml = byteseek.loads(
        "first:\n  yaml_shared_key: 1\nsecond:\n  yaml_shared_key: 2\n", "yaml"
    )
    assert next(iter(yaml["first"])) is next(iter(yaml["second"]))

    toml = byteseek.loads(
        "[first]\ntoml_shared_key = 1\n[second]\ntoml_shared_key = 2\n", "toml"
    )
    assert next(iter(toml["first"])) is next(iter(toml["second"]))
