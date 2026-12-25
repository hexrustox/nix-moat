#!/usr/bin/env python3
"""Validate and deterministically sanitize a single-image Docker base archive."""

import hashlib
import io
import json
import sys
import tarfile


def fail(message):
    sys.stderr.write(f"nix-moat: invalid base image archive: {message}\n")
    raise SystemExit(1)


def normalize_name(name):
    while name.startswith("./"):
        name = name[2:]
    return name


def read_member(archive, member, name):
    try:
        handle = archive.extractfile(member)
    except (KeyError, tarfile.TarError, OSError) as error:
        fail(f"cannot read entry '{name}': {error}")
    if handle is None:
        fail(f"entry '{name}' is not a regular file")
    try:
        return handle.read()
    except (tarfile.TarError, OSError) as error:
        fail(f"cannot read entry '{name}': {error}")


def parse_json(data, name, description):
    try:
        return json.loads(data.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as error:
        fail(f"malformed {description} '{name}': {error}")


def sanitize_env(config, config_name):
    config_section = config.get("config")
    if config_section is None:
        config_section = {}
    if not isinstance(config_section, dict):
        fail(f"malformed image config '{config_name}': config is not an object")
    env = config_section.get("Env")
    if env is None:
        env = []
    if not isinstance(env, list) or not all(isinstance(entry, str) for entry in env):
        fail(f"malformed image config '{config_name}': Env is not a list of strings")
    home = ""
    path = ""
    preserved = []
    for entry in env:
        key, separator, value = entry.partition("=")
        if key == "SSL_CERT_FILE":
            continue
        if key == "HOME":
            home = value if separator else ""
            continue
        if key == "PATH":
            path = value if separator else ""
            continue
        preserved.append(entry)
    home_value = home if home else "/root"
    path_value = f"{path}:/bin" if path else "/bin"
    return preserved + [f"HOME={home_value}", f"PATH={path_value}"]


def sanitize(source_path, destination_path):
    try:
        archive = tarfile.open(source_path, "r:*")
    except (tarfile.TarError, OSError) as error:
        fail(f"cannot read archive: {error}")

    with archive:
        entries = {}
        try:
            for member in archive.getmembers():
                name = normalize_name(member.name)
                if name in ("", "."):
                    continue
                if not member.isfile():
                    continue
                if name in entries:
                    fail(f"duplicate archive entry '{name}'")
                entries[name] = member
        except (tarfile.TarError, OSError) as error:
            fail(f"cannot read archive: {error}")

        if "manifest.json" not in entries:
            fail("missing manifest 'manifest.json'")
        manifest_data = read_member(archive, entries["manifest.json"], "manifest.json")
        manifest = parse_json(manifest_data, "manifest.json", "manifest")
        if not isinstance(manifest, list):
            fail("malformed manifest 'manifest.json': expected a JSON array")
        if len(manifest) != 1:
            fail(
                "expected exactly one image in manifest 'manifest.json'; "
                f"found {len(manifest)}"
            )
        image_entry = manifest[0]
        if not isinstance(image_entry, dict):
            fail("malformed manifest 'manifest.json': image entry is not an object")

        config_ref = image_entry.get("Config")
        if not isinstance(config_ref, str) or config_ref == "":
            fail("malformed manifest 'manifest.json': missing image config reference")
        config_name = normalize_name(config_ref)
        if config_name not in entries:
            fail(f"missing image config '{config_name}'")
        config = parse_json(
            read_member(archive, entries[config_name], config_name),
            config_name,
            "image config",
        )
        if not isinstance(config, dict):
            fail(f"malformed image config '{config_name}': expected a JSON object")

        layers = image_entry.get("Layers")
        if not isinstance(layers, list) or not all(
            isinstance(layer, str) and layer != "" for layer in layers
        ):
            fail("malformed manifest 'manifest.json': missing or invalid Layers list")
        layer_names = []
        for layer in layers:
            layer_name = normalize_name(layer)
            if layer_name not in entries:
                fail(f"missing image layer '{layer_name}'")
            layer_names.append(layer_name)

        # Keep only the settled base Env rules; discard all other base config
        # fields so the moat image keeps its managed configuration.
        sanitized_config = dict(config)
        sanitized_config["config"] = {"Env": sanitize_env(config, config_name)}
        config_bytes = json.dumps(
            sanitized_config,
            ensure_ascii=False,
            separators=(",", ":"),
            sort_keys=True,
        ).encode("utf-8")
        config_digest = hashlib.sha256(config_bytes).hexdigest()
        new_config_name = f"{config_digest}.json"
        if new_config_name in layer_names:
            fail(f"base archive layer collides with sanitized config '{new_config_name}'")

        sanitized_manifest = [
            {
                "Config": new_config_name,
                "Layers": layer_names,
                "RepoTags": [],
            }
        ]
        manifest_bytes = json.dumps(
            sanitized_manifest,
            ensure_ascii=False,
            separators=(",", ":"),
            sort_keys=True,
        ).encode("utf-8")

        try:
            output = tarfile.open(destination_path, "w", format=tarfile.GNU_FORMAT)
        except (tarfile.TarError, OSError) as error:
            fail(f"cannot write sanitized archive: {error}")
        with output:
            generated = {
                "manifest.json": manifest_bytes,
                new_config_name: config_bytes,
            }
            for name in sorted(set(generated) | set(layer_names)):
                if name in generated:
                    add_bytes(output, name, generated[name])
                else:
                    member = entries[name]
                    try:
                        handle = archive.extractfile(member)
                    except (KeyError, tarfile.TarError, OSError) as error:
                        fail(f"cannot read layer '{name}': {error}")
                    if handle is None:
                        fail(f"layer '{name}' is not a regular file")
                    add_stream(output, name, handle, member.size)


def normalized_tarinfo(name, size):
    info = tarfile.TarInfo(name)
    info.size = size
    info.mode = 0o644
    info.mtime = 0
    info.uid = 0
    info.gid = 0
    info.uname = ""
    info.gname = ""
    info.type = tarfile.REGTYPE
    return info


def add_bytes(output, name, data):
    output.addfile(normalized_tarinfo(name, len(data)), io.BytesIO(data))


def add_stream(output, name, handle, size):
    output.addfile(normalized_tarinfo(name, size), handle)


def main():
    if len(sys.argv) != 3:
        sys.stderr.write(
            "nix-moat: invalid base image archive: expected source and destination paths\n"
        )
        raise SystemExit(1)
    sanitize(sys.argv[1], sys.argv[2])


if __name__ == "__main__":
    main()
