#!/usr/bin/env python3
"""Validate and deterministically sanitize a single-image Docker base archive."""

import hashlib
import io
import json
import sys
import tarfile
import tempfile

MANAGED_DB_PREFIX = "nix/var/nix/db"


def fail(message):
    sys.stderr.write(f"nix-moat: invalid base image archive: {message}\n")
    raise SystemExit(1)


def fail_usage(message):
    sys.stderr.write(f"nix-moat: invalid arguments: {message}\n")
    raise SystemExit(2)


def normalize_name(name):
    while name.startswith("./"):
        name = name[2:]
    return name


def normalize_layer_name(name):
    name = normalize_name(name)
    while name.startswith("/"):
        name = name[1:]
    return name.rstrip("/")


class Archive:
    def __init__(self, path):
        try:
            self.archive = tarfile.open(path, "r:*")
        except (tarfile.TarError, OSError) as error:
            fail(f"cannot read archive: {error}")
        self.entries = None

    def __enter__(self):
        return self

    def __exit__(self, exception_type, exception, traceback):
        self.archive.close()

    def load_entries(self):
        entries = {}
        try:
            for member in self.archive.getmembers():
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
        self.entries = entries
        return entries

    def open_member(self, member, name):
        try:
            handle = self.archive.extractfile(member)
        except (KeyError, tarfile.TarError, OSError) as error:
            fail(f"cannot read entry '{name}': {error}")
        if handle is None:
            fail(f"entry '{name}' is not a regular file")
        return handle

    def read_member(self, name):
        handle = self.open_member(self.entries[name], name)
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
    if path:
        path_entries = [entry for entry in path.split(":") if entry != "/bin"]
        path_value = ":".join(["/bin", *path_entries])
    else:
        path_value = "/bin"
    return preserved + [f"HOME={home_value}", f"PATH={path_value}"]


def read_image(archive):
    entries = archive.load_entries()
    if "manifest.json" not in entries:
        fail("missing manifest 'manifest.json'")
    manifest_data = archive.read_member("manifest.json")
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
        archive.read_member(config_name),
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
    return config, config_name, layer_names


def read_managed_store_paths(path):
    try:
        with open(path, "r", encoding="utf-8") as handle:
            lines = handle.readlines()
    except OSError as error:
        fail(f"cannot read managed store path list '{path}': {error}")
    paths = set()
    for line in lines:
        value = line.strip()
        if not value:
            continue
        normalized = value.lstrip("/")
        if (
            not normalized.startswith("nix/store/")
            or "/" in normalized[len("nix/store/") :]
        ):
            fail(f"malformed managed store path '{value}' in '{path}'")
        paths.add(normalized)
    if not paths:
        fail(f"empty managed store path list '{path}'")
    return paths


def layer_entry_excluded(name, managed_store_paths):
    normalized = normalize_layer_name(name)
    if normalized == MANAGED_DB_PREFIX or normalized.startswith(MANAGED_DB_PREFIX + "/"):
        return True
    store_prefix = "nix/store/"
    if normalized.startswith(store_prefix):
        entry = normalized[len(store_prefix) :].split("/", 1)[0]
        if store_prefix + entry in managed_store_paths:
            return True
    return False


def rewrite_layer(archive, name, managed_store_paths):
    member = archive.entries[name]
    source = archive.open_member(member, name)
    output = tempfile.TemporaryFile()
    try:
        with tarfile.open(fileobj=source, mode="r|*") as source_tar:
            with tarfile.open(
                fileobj=output, mode="w", format=tarfile.GNU_FORMAT
            ) as output_tar:
                for info in source_tar:
                    if layer_entry_excluded(info.name, managed_store_paths):
                        continue
                    if info.islnk() and layer_entry_excluded(
                        info.linkname, managed_store_paths
                    ):
                        continue
                    data = None
                    if info.isreg():
                        try:
                            data = source_tar.extractfile(info)
                        except (KeyError, tarfile.TarError, OSError) as error:
                            fail(
                                f"cannot read entry '{info.name}' in layer '{name}': {error}"
                            )
                        if data is None:
                            fail(
                                f"entry '{info.name}' in layer '{name}' is not a regular file"
                            )
                    info.mtime = 0
                    info.uid = 0
                    info.gid = 0
                    info.uname = ""
                    info.gname = ""
                    try:
                        output_tar.addfile(info, data)
                    except (tarfile.TarError, OSError) as error:
                        fail(f"cannot write layer '{name}': {error}")
                    if data is not None:
                        data.close()
    except (tarfile.TarError, OSError) as error:
        output.close()
        fail(f"cannot read image layer '{name}': {error}")
    finally:
        source.close()
    try:
        output.seek(0, io.SEEK_END)
        size = output.tell()
        output.seek(0)
    except OSError as error:
        output.close()
        fail(f"cannot write layer '{name}': {error}")
    return output, size


def write_archive(archive, destination_path, config_bytes, manifest_bytes, new_config_name, layer_names, managed_store_paths):
    try:
        output = tarfile.open(destination_path, "w", format=tarfile.GNU_FORMAT)
    except (tarfile.TarError, OSError) as error:
        fail(f"cannot write sanitized archive: {error}")
    generated = {
        "manifest.json": manifest_bytes,
        new_config_name: config_bytes,
    }
    with output:
        for name in sorted(set(generated) | set(layer_names)):
            if name in generated:
                add_bytes(output, name, generated[name])
            else:
                layer_file, layer_size = rewrite_layer(archive, name, managed_store_paths)
                try:
                    add_stream(output, name, layer_file, layer_size)
                except (tarfile.TarError, OSError) as error:
                    fail(f"cannot write sanitized archive: {error}")
                finally:
                    layer_file.close()


def sanitize(source_path, destination_path, managed_store_paths):
    with Archive(source_path) as archive:
        config, config_name, layer_names = read_image(archive)
        # Keep only the settled base Env rules; discard all other base config
        # fields so the moat image keeps its managed configuration.
        sanitized_config = {"config": {"Env": sanitize_env(config, config_name)}}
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
        write_archive(
            archive,
            destination_path,
            config_bytes,
            manifest_bytes,
            new_config_name,
            layer_names,
            managed_store_paths,
        )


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
    if len(sys.argv) != 4:
        fail_usage(
            "expected managed store path list, source archive, and destination archive"
        )
    managed_store_paths = read_managed_store_paths(sys.argv[1])
    sanitize(sys.argv[2], sys.argv[3], managed_store_paths)


if __name__ == "__main__":
    main()
