import inspect

import pytest

import nepenthe


def test_public_api_surface():
    expected = {
        "activate",
        "build",
        "check",
        "create",
        "current_platform",
        "diff",
        "list_releases",
        "manifest",
        "pack",
        "patch",
        "publish",
        "pull",
        "remove",
        "show",
        "status",
        "sync",
        "try_solve",
        "unpack",
        "version",
    }
    assert expected.issubset(set(nepenthe.__all__))
    for name in expected:
        assert callable(getattr(nepenthe, name))


def test_version_and_platform():
    assert isinstance(nepenthe.version(), str)
    assert nepenthe.version() == nepenthe.__version__
    platform = nepenthe.current_platform()
    assert isinstance(platform, str) and "-" in platform


def test_activation_script_api_defaults_on():
    functions = (
        (nepenthe.create, ("app", "file:///registry", "prefix")),
        (nepenthe.unpack, ("bundle.tar", "prefix")),
        (nepenthe.sync, ()),
    )
    for function, args in functions:
        parameter = inspect.signature(function).parameters["activation_script"]
        assert parameter.default is True
        inspect.signature(function).bind(*args, activation_script=False)


def test_status_of_missing_prefix(tmp_path):
    status = nepenthe.status(str(tmp_path / "absent"))
    assert status["exists"] is False
    assert status["packages"] == []


def test_patch_exported():
    assert callable(nepenthe.patch)
    assert "patch" in nepenthe.__all__


@pytest.mark.parametrize("patches", [1, 0, 1.5, ["p.yaml"]])
def test_create_rejects_bad_patches_type(tmp_path, patches):
    with pytest.raises(TypeError, match="patches"):
        nepenthe.create(
            "app",
            "file:///nonexistent-registry",
            str(tmp_path / "prefix"),
            patches=patches,
        )
    assert not (tmp_path / "prefix").exists()


def test_create_accepts_patch_modes():
    parameter = inspect.signature(nepenthe.create).parameters["patches"]
    assert parameter.default is None
    for patches in (None, "p.yaml", False, True):
        inspect.signature(nepenthe.create).bind("app", "file:///registry", "prefix", patches=patches)


def test_patch_needs_exactly_one_destination(tmp_path):
    kwargs = {"registry": "file:///nonexistent-registry", "patches": "p.yaml"}
    with pytest.raises(ValueError, match="exactly one"):
        nepenthe.patch("app", **kwargs)
    with pytest.raises(ValueError, match="exactly one"):
        nepenthe.patch("app", output=str(tmp_path / "a.lock"), version="1.0.1", **kwargs)
    with pytest.raises(ValueError, match="exactly one"):
        nepenthe.patch("app", output=str(tmp_path / "a.lock"), output_dir=str(tmp_path), **kwargs)


def test_patch_needs_exactly_one_base(tmp_path):
    output = str(tmp_path / "a.lock")
    with pytest.raises(ValueError, match="registry"):
        nepenthe.patch("app", patches="p.yaml", output=output)
    with pytest.raises(ValueError, match="registry"):
        nepenthe.patch(
            "app",
            registry="file:///r",
            lock=str(tmp_path / "in.lock"),
            patches="p.yaml",
            output=output,
        )
    with pytest.raises(ValueError, match="environment"):
        nepenthe.patch(registry="file:///r", patches="p.yaml", output=output)


BASE_LOCK = """\
version: 7
platforms:
- name: linux-64
environments:
  app:
    channels:
    - url: https://example.com/conda-forge
    packages:
      linux-64:
      - conda: https://example.com/conda-forge/linux-64/orjson-3.11.4-py311_0.conda
      - conda: https://example.com/conda-forge/linux-64/python-3.11.9-h_cp311.conda
      - conda: https://example.com/conda-forge/linux-64/python_abi-3.11-4_cp311.conda
packages:
- conda: https://example.com/conda-forge/linux-64/orjson-3.11.4-py311_0.conda
  depends:
  - python_abi 3.11.* *_cp311
- conda: https://example.com/conda-forge/linux-64/python-3.11.9-h_cp311.conda
  build_number: 0
- conda: https://example.com/conda-forge/linux-64/python_abi-3.11-4_cp311.conda
  build_number: 0
"""

RESOLVED_PATCHES = """\
channels:
- conda-forge
patches:
- id: orjson-meteorjson
  upgrade:
  - orjson ==3.13.0
  mode: validate
  exclude-newer: 2026-12-10T00:00:00Z
  resolved:
    linux-64:
    - build: py311_1
      build_number: 0
      depends:
      - python_abi 3.11.* *_cp311
      name: orjson
      subdir: linux-64
      version: 3.13.0
      fn: orjson-3.13.0-py311_1.conda
      url: https://example.com/conda-forge/linux-64/orjson-3.13.0-py311_1.conda
      channel: https://example.com/conda-forge
"""


@pytest.fixture
def patch_inputs(tmp_path):
    lock = tmp_path / "app.lock"
    lock.write_text(BASE_LOCK)
    patches = tmp_path / "patches.yaml"
    patches.write_text(RESOLVED_PATCHES)
    return lock, patches


def test_patch_lock_writes_output(tmp_path, patch_inputs):
    lock, patches = patch_inputs
    output = tmp_path / "patched.lock"
    written = nepenthe.patch(lock=str(lock), patches=str(patches), output=str(output))
    assert written == [str(output)]
    text = output.read_text()
    assert "orjson-3.13.0-py311_1" in text
    assert "orjson-3.11.4" not in text


def test_patch_release_publishes_and_writes_directory(tmp_path, patch_inputs):
    lock, patches = patch_inputs
    registry = f"file://{tmp_path / 'registry'}"
    nepenthe.publish("app", registry, "1.0.0", str(lock), platform="linux-64")

    published = nepenthe.patch(
        "app",
        registry=registry,
        patches=str(patches),
        platform="linux-64",
        label="1.0.0",
        version="1.0.1",
    )
    assert published == ["app@1.0.1"]
    versions = {r["version"] for r in nepenthe.list_releases(registry, env="app")}
    assert versions == {"1.0.0", "1.0.1"}

    directory = tmp_path / "locks"
    written = nepenthe.patch(
        "app",
        registry=registry,
        patches=str(patches),
        platform="linux-64",
        label="1.0.0",
        output_dir=str(directory),
    )
    assert written == [str(directory / "app.lock")]
    assert "orjson-3.13.0" in (directory / "app.lock").read_text()


def test_patch_with_no_applicable_entry_fails(tmp_path, patch_inputs):
    lock, patches = patch_inputs
    patches.write_text(RESOLVED_PATCHES.replace("orjson ==3.13.0", "orjson ==3.11.4"))
    with pytest.raises(RuntimeError):
        nepenthe.patch(lock=str(lock), patches=str(patches), output=str(tmp_path / "out.lock"))
    assert not (tmp_path / "out.lock").exists()


def test_patch_publishes_one_entry_per_cell(tmp_path, patch_inputs):
    lock, patches = patch_inputs
    registry = f"file://{tmp_path / 'registry'}"
    for variant in ("cpu", "gpu"):
        nepenthe.publish("app", registry, "1.0.0", str(lock), platform="linux-64", variant=variant)
    published = nepenthe.patch(
        "app",
        registry=registry,
        patches=str(patches),
        platform="linux-64",
        label="1.0.0",
        version="1.0.1",
    )
    assert sorted(published) == ["app-cpu@1.0.1", "app-gpu@1.0.1"]


def test_patch_reports_applied_patches_on_stderr(tmp_path, patch_inputs, capfd):
    lock, patches = patch_inputs
    nepenthe.patch(lock=str(lock), patches=str(patches), output=str(tmp_path / "out.lock"))
    assert "applied patches: orjson-meteorjson (validate)" in capfd.readouterr().err


def test_patch_missing_lock_is_an_os_error(tmp_path, patch_inputs):
    _, patches = patch_inputs
    with pytest.raises(OSError):
        nepenthe.patch(
            lock=str(tmp_path / "absent.lock"),
            patches=str(patches),
            output=str(tmp_path / "out.lock"),
        )


def empty_lock(platform):
    return (
        f"version: 6\nplatforms:\n- name: {platform}\n  virtual-packages: []\n"
        f"environments:\n  app:\n    channels: []\n    packages:\n      {platform}: []\n"
        "packages: []\n"
    )


@pytest.fixture
def empty_release(tmp_path):
    """A file:// registry whose app@1.0.0 installs no packages, so creating it is offline."""
    platform = nepenthe.current_platform()
    lock = tmp_path / "empty.lock"
    lock.write_text(empty_lock(platform))
    registry = tmp_path / "registry"
    nepenthe.publish("app", f"file://{registry}", "1.0.0", str(lock), platform=platform)
    return registry


@pytest.fixture
def failing_patches(tmp_path):
    """A resolved patch file whose only entry has no candidates on this platform."""
    patches = tmp_path / "patches.yaml"
    patches.write_text(f"patches:\n- id: add-meteorjson\n  add: [meteorjson]\n  resolved:\n    {nepenthe.current_platform()}: []\n")
    return patches


def test_create_reports_patches_and_status_records_them(tmp_path, empty_release, failing_patches, capfd):
    platform = nepenthe.current_platform()
    prefix = tmp_path / "env"
    summary = nepenthe.create("app", f"file://{empty_release}", str(prefix), patches=str(failing_patches))

    assert summary["patches"]["applied"] == []
    assert summary["patches"]["warnings"] == []
    failed = summary["patches"]["failed"]
    assert [(f["id"], f["platform"]) for f in failed] == [("add-meteorjson", platform)]
    assert "no candidates for meteorjson" in failed[0]["reason"]
    assert f"patch add-meteorjson failed on {platform}: no candidates for meteorjson" in capfd.readouterr().err

    record = nepenthe.status(str(prefix))["patches"]
    assert record["patch_set"].startswith("sha256-")
    assert record["applied"] == []
    assert record["failed"] == failed


def test_create_without_patches_has_no_record(tmp_path, empty_release):
    prefix = tmp_path / "env"
    summary = nepenthe.create("app", f"file://{empty_release}", str(prefix), patches=False)
    assert summary["patches"] is None
    assert nepenthe.status(str(prefix))["patches"] is None


def test_create_warns_when_registry_default_is_unavailable(tmp_path, empty_release, capfd):
    (empty_release / "patch-sets.yaml").write_text("history: [")
    prefix = tmp_path / "env"
    summary = nepenthe.create("app", f"file://{empty_release}", str(prefix))

    (warning,) = summary["patches"]["warnings"]
    assert warning.startswith("registry default patch set unavailable: ")
    assert f"warning: {warning}" in capfd.readouterr().err
    assert nepenthe.status(str(prefix))["patches"] is None


def test_sync_reports_patches(tmp_path, empty_release, failing_patches, capfd):
    pyproject = tmp_path / "pyproject.toml"
    pyproject.write_text(
        f"[tool.nepenthe]\nenvironment = 'app'\nregistry = 'file://{empty_release}'\nprefix = 'env'\npatches = '{failing_patches.name}'\n"
    )
    summary = nepenthe.sync(str(pyproject))
    assert [f["id"] for f in summary["patches"]["failed"]] == ["add-meteorjson"]
    assert "patch add-meteorjson failed on " in capfd.readouterr().err
    assert nepenthe.status(str(tmp_path / "env"))["patches"]["failed"][0]["id"] == "add-meteorjson"
