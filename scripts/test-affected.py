#!/usr/bin/env python3
"""El plan de la puerta del dia a dia: que ha cambiado, que toca y que se corre.

`scripts/test-affected.sh` es la puerta que se abre cada diez minutos. Ese
script decide COMO se corre; este fichero decide QUE. La separacion tiene un
motivo: la decision necesita los METADATOS del workspace --que fichero es de
que paquete y quien depende de quien-- y eso es una pregunta de datos, no de
shell.

Subcomandos:

  plan     lee los ficheros cambiados (por la entrada estandar) y los
           metadatos, y escribe el plan: las causas, los paquetes afectados y
           los gates con su razon.
  explain  imprime el plan para una persona: que cambio, que toca y por que.
  report   junta el plan con el resultado de los gates y escribe el informe
           JSON.

La dedupecion de los paquetes afectados es por DEPENDENCIAS y no por rutas:
cambiar el nucleo toca el nucleo, la API y todo lo de encima. Y un paquete
cuyo codigo no ha cambiado pero cuyo proveedor si puede tener un resultado
distinto, y por eso tambien se prueban.

Códigos de salida:
  0  el plan se ha escrito, o el informe dice PASS
  1  el informe dice FAIL o NOT_RUN
  2  el plan no se se ha podido calcular; el shell lo trata como fallo

`main()` PROPAGA el codigo del subcomando (`sys.exit`): descartarlo hacia que
`report` saliera siempre con 0 aunque el informe dijera FAIL o NOT_RUN.

Contrato del modo `--plan` (HSP-293): un plan no ejecuta nada, asi que todos
sus gates son NOT_RUN por construccion. Eso NO es un fallo: `report --mode plan`
sale con 0 de forma deliberada, y el informe sigue diciendo result NOT_RUN.
Solo el modo `run` convierte FAIL o NOT_RUN en un codigo distinto de 0.

Propiedad de los ficheros (HSP-293):
  - `build.rs` de un paquete es del paquete (`Package.owns`).
  - Un fichero que no es Markdown dentro del directorio de un miembro que no
    es la raiz (por ejemplo un `.sql` o `.json` leido con `include_str!`) es
    del miembro: el codigo puede incluirlo en tiempo de compilacion.
  - Un `.rs` que no es de ningun paquete NO se descarta como `other`: el plan
    falla (codigo 2) con el motivo, porque no se sabe que gate lo prueba. No
    se intenta adivinar el dueno de los ficheros incluidos desde fuera del
    directorio de su paquete (`include_str!("../../x")`): ese caso no es
    viable sin analizar el codigo, y queda cubierto por el fallo explicito
    solo si el fichero es `.rs`.
"""
import argparse
import json
import os
import re
import subprocess
import sys

SCHEMA = "hodei.test-affected/v1"

# The policy engine: packages depending on it evaluate Cedar policies.
POLICY_ENGINE = "cedar-policy"

# Directories that contain package code. `build.rs` lives at the package root.
CODE_DIRECTORIES = ("src", "tests", "benches", "examples")

# Special repository gates.
OPENAPI_GATE = "openapi"
FRONTEND_GATE = "frontend"
CI_SUITES_GATE = "ci_suites"
COMPOSE_GATE = "compose-smoke"
HELM_GATE = "helm-chart"
SCRIPTS_GATE = "scripts:python"

# The gate that ties the fixture of the console to the truth of the backend.
CONSOLE_FIXTURE_GATE = "hsp385_console_fixture"

# Global toolchain/lint/workspace configuration files that affect all crates.
GLOBAL_TOOLCHAIN_FILES = frozenset({
    "rust-toolchain",
    "rust-toolchain.toml",
    "clippy.toml",
    ".clippy.toml",
    "rustfmt.toml",
    ".rustfmt.toml",
    "deny.toml",
    "Cross.toml",
})

# Explicit allowlist of non-executable documentation / VCS metadata files that
# genuinely cannot alter build or test outcomes. Everything else unclassified
# escalates fail-closed to the full workspace.
NON_EXECUTABLE_DOC_NAMES = frozenset({
    "LICENSE",
    "LICENSE-APACHE",
    "LICENSE-MIT",
    "NOTICE",
    ".gitignore",
    ".gitattributes",
    ".editorconfig",
})

# Resource-isolation policy for PipelineK suites: only pure in-process suites
# with isolated fixtures may run in parallel; suites touching Dgraph, Podman,
# shared ports, or shared target/uat directories stay strictly serialized.
ISOLATED_SUITES = frozenset({
    "fast (unit and contract)",
    "integration (database)",
    "fast doctests",
    "scripts (python contracts)",
    "contract (openapi)",
})

EXCLUSIVE_SUITE_RESOURCES = {
    "integration (dgraph)": ["dgraph", "podman", "ports"],
    "infrastructure (boot and processes)": ["dgraph", "podman", "ports", "filesystem_uat"],
    "e2e (real clients and conformance)": ["podman", "ports", "oci_conformance"],
}

# Causes that require fail-closed escalation to the full workspace.
GLOBAL_ESCALATION_CAUSES = frozenset({
    "lockfile",
    "workspace-manifest",
    "toolchain",
    "unclassified",
})


def _strip_dot_slash(path):
    """Remove a leading './' prefix without stripping dotfiles like '.cargo/'."""
    while path.startswith("./"):
        path = path[2:]
    return path


def is_toolchain_file(path):
    """Return True if path configures Rust toolchain, Cargo, formatting, lint, or deny rules."""
    normalized = _strip_dot_slash(path)
    if normalized in GLOBAL_TOOLCHAIN_FILES:
        return True
    return normalized.startswith(".cargo/")


def is_python_ci_script(path):
    """Return True if path is one of the local Python planner/history scripts or their tests."""
    normalized = _strip_dot_slash(path)
    if os.path.dirname(normalized) != "scripts":
        return False
    name = os.path.basename(normalized)
    return name in ("test-affected.py", "test-cost-history.py") or (
        name.startswith("test_") and name.endswith(".py")
    )


def is_non_executable_doc(path):
    """Return True only for explicitly safe documentation or VCS metadata files."""
    normalized = _strip_dot_slash(path)
    name = os.path.basename(normalized)
    if normalized.startswith("docs/openapi/"):
        return False
    if name in NON_EXECUTABLE_DOC_NAMES or name.startswith("LICENSE"):
        return True
    return normalized.endswith(".md")


def parse_pipeline_suites(root):
    """Parse stage -> test target list from pipeline.kts when present."""
    pipeline_path = os.path.join(root, "pipeline.kts")
    if not os.path.isfile(pipeline_path):
        return {}
    try:
        with open(pipeline_path, encoding="utf-8") as handle:
            text = handle.read()
    except OSError:
        return {}

    suites = {}
    cursor = 0
    marker = 'stage("'
    while True:
        pos = text.find(marker, cursor)
        if pos == -1:
            break
        name_start = pos + len(marker)
        name_end = text.find('"', name_start)
        if name_end == -1:
            break
        stage_name = text[name_start:name_end]
        body_start = text.find("{", name_end)
        if body_start == -1:
            break
        depth = 0
        in_string = False
        idx = body_start
        while idx < len(text):
            ch = text[idx]
            if in_string:
                if ch == "\\":
                    idx += 2
                    continue
                if ch == '"':
                    in_string = False
            else:
                if ch == '"':
                    in_string = True
                elif ch == "{":
                    depth += 1
                elif ch == "}":
                    depth -= 1
                    if depth == 0:
                        break
            idx += 1
        body = text[body_start : idx + 1]
        targets = re.findall(r"--test\s+([A-Za-z0-9_]+)", body)
        if targets:
            suites[stage_name] = targets
        cursor = idx + 1
    return suites


def classify_suite_resources(suite_name):
    """Classify a PipelineK suite as isolated (parallelizable) or exclusive (serialized)."""
    if suite_name in ISOLATED_SUITES:
        return {
            "suite": suite_name,
            "isolation": "isolated",
            "parallelizable": True,
            "shared_resources": [],
            "test_threads": None,
        }
    resources = EXCLUSIVE_SUITE_RESOURCES.get(suite_name)
    if resources is not None:
        return {
            "suite": suite_name,
            "isolation": "exclusive",
            "parallelizable": False,
            "shared_resources": list(resources),
            "test_threads": 1,
        }
    # Fail-closed: an unknown suite is treated as exclusive until classified.
    return {
        "suite": suite_name or "unclassified",
        "isolation": "exclusive",
        "parallelizable": False,
        "shared_resources": ["unknown_shared_state"],
        "test_threads": 1,
    }


def classify_target_resources(target_name, target_to_suite):
    """Classify a single integration test target by its PipelineK suite or naming heuristic."""
    suite_name = target_to_suite.get(target_name)
    if suite_name is not None:
        return classify_suite_resources(suite_name)
    # Heuristic fallback when pipeline.kts is absent (e.g. minimal fixture repos).
    lower = target_name.lower()
    if any(token in lower for token in ("dgraph", "_it", "oci_e2e", "compose", "podman", "backup_restore", "ha_failover")):
        return {
            "suite": "exclusive-inferred",
            "isolation": "exclusive",
            "parallelizable": False,
            "shared_resources": ["dgraph", "podman", "ports"],
            "test_threads": 1,
        }
    return {
        "suite": "fast (unit and contract)",
        "isolation": "isolated",
        "parallelizable": True,
        "shared_resources": [],
        "test_threads": None,
    }


def deduplicate_targets(target_entries):
    """Deduplicate selected test targets so each (package, target) executes at most once."""
    seen = {}
    ordered = []
    for item in target_entries:
        key = (item.get("package"), item.get("target"))
        if key not in seen:
            entry = dict(item)
            entry["reasons"] = list(item.get("reasons") or ([item["reason"]] if item.get("reason") else []))
            seen[key] = entry
            ordered.append(entry)
        else:
            existing = seen[key]
            for reason in item.get("reasons") or ([item["reason"]] if item.get("reason") else []):
                if reason and reason not in existing["reasons"]:
                    existing["reasons"].append(reason)
            # Fail-closed merge: if any classification is exclusive, keep exclusive.
            if not item.get("parallelizable", False):
                existing["isolation"] = "exclusive"
                existing["parallelizable"] = False
                merged_res = sorted(
                    set(existing.get("shared_resources") or [])
                    | set(item.get("shared_resources") or [])
                )
                existing["shared_resources"] = merged_res
                existing["test_threads"] = 1
    for entry in ordered:
        entry["reason"] = "; ".join(entry["reasons"])
    return ordered


def deduplicate_gates(gates):
    """Deduplicate gates and subsume narrow test-target gates already covered by test:<pkg>."""
    deduped = []
    by_name = {}
    subsumed = []

    # First pass: merge duplicate gate names deterministically.
    for gate in gates:
        name = gate["gate"]
        if name in by_name:
            existing = by_name[name]
            if gate["reason"] and gate["reason"] not in existing["reason"]:
                existing["reason"] = f"{existing['reason']}; {gate['reason']}"
            continue
        copy = dict(gate)
        by_name[name] = copy
        deduped.append(copy)

    # Identify packages whose full test suite (`cargo test -p <pkg>`) is already scheduled.
    full_test_packages = {
        gate["package"]: gate
        for gate in deduped
        if gate["kind"] == "test" and gate.get("package") and "--test " not in gate.get("command", "")
    }

    # Second pass: drop narrow `--test <target>` gates already executed by `test:<pkg>`.
    final_gates = []
    for gate in deduped:
        cmd = gate.get("command", "")
        match = re.match(r"^cargo test -p (\S+) --test (\S+)$", cmd)
        if match:
            pkg_name, target_name = match.group(1), match.group(2)
            covering = full_test_packages.get(pkg_name)
            if covering is not None and covering is not gate:
                if gate["reason"] and gate["reason"] not in covering["reason"]:
                    covering["reason"] = f"{covering['reason']}; {gate['reason']}"
                subsumed.append(
                    {
                        "gate": gate["gate"],
                        "target": target_name,
                        "package": pkg_name,
                        "subsumed_by": covering["gate"],
                    }
                )
                continue
        final_gates.append(gate)

    return final_gates, subsumed


def is_deploy_file(path):
    """Si el fichero cambia lo que `scripts/compose-smoke.sh` verifica (HSP-273).

    Los ficheros compose, la imagen (`Containerfile`), el despliegue de Garage
    y el propio smoke y sus ayudantes.
    """
    name = os.path.basename(path)
    directory = os.path.dirname(path)
    if directory == "" and (
        (name.startswith("compose") and name.endswith((".yaml", ".yml")))
        or name == "compose.env.example"
        or name == "Containerfile"
    ):
        return True
    if path.startswith("deploy/garage/"):
        return True
    return directory == "scripts" and name.startswith("compose-smoke")


def is_chart_file(path):
    """Si el fichero cambia lo que `scripts/test-helm-chart.sh` verifica (HSP-269)."""
    name = os.path.basename(path)
    return path.startswith("charts/") or (
        os.path.dirname(path) == "scripts"
        and (name == "test-helm-chart.sh" or name == "garage-admin-double.py")
    )


def fail(message):
    """Un fallo del plan: el shell lo traduce a un fallo del gate."""
    print(message, file=sys.stderr)
    raise SystemExit(2)


# ───────────────────────── los metadatos ─────────────────────────


class Package:
    """Un paquete del workspace y lo que se sabe de el."""

    def __init__(self, raw):
        self.name = raw["name"]
        self.manifest_path = raw["manifest_path"]
        self.directory = os.path.dirname(raw["manifest_path"])
        self.targets = raw["targets"]
        self.src_paths = [target["src_path"] for target in self.targets]
        self.has_tests = any("test" in target["kind"] for target in self.targets)
        # Los directorios donde vive el codigo de este paquete.
        self.code_directories = set()
        for src_path in self.src_paths:
            directory = os.path.dirname(src_path)
            if os.path.basename(directory) in CODE_DIRECTORIES:
                self.code_directories.add(directory)
        # Los paquetes del workspace de los que depende, por METADATOS: la
        # dependencia con ruta se resuelve contra el manifiesto que la nombra,
        # y no contra un nombre que puede estar renombrado.
        self.depends_on = set()
        # Si habla Cedar.
        self.speaks_policy = False

    def owns(self, path):
        """Si el fichero es de este paquete.

        El path es ABSOLUTO: los metadatos dan las rutas en absoluto y el
        diff las da en relativo, y los dos lados tienen que hablar el mismo
        idioma.
        """
        if path in self.src_paths or path == self.manifest_path:
            return True
        if path == os.path.join(self.directory, "build.rs"):
            return True
        return any(path.startswith(directory + "/") for directory in self.code_directories)

    def owns_asset(self, path):
        """Si el fichero esta dentro del directorio del paquete y no es doc.

        Cubre los ficheros que el codigo incluye con `include_str!` o
        `include_bytes!`. Los Markdown se excluyen: documentar no cambia el
        resultado de las pruebas.
        """
        if path.endswith(".md"):
            return False
        return path.startswith(self.directory + "/")


def load_metadata(root):
    """Los metadatos del workspace: la fuente de verdad del grafo."""
    completed = subprocess.run(
        [
            "cargo",
            "metadata",
            "--format-version",
            "1",
            "--no-deps",
            "--manifest-path",
            os.path.join(root, "Cargo.toml"),
        ],
        capture_output=True,
        text=True,
        cwd=root,
    )
    if completed.returncode != 0:
        fail(
            "los metadatos del workspace no se pudieron leer; sin ellos no se puede saber "
            "que paquetes estan afectados:\n" + completed.stderr.strip()
        )
    try:
        return json.loads(completed.stdout)
    except json.JSONDecodeError as error:
        fail(f"los metadatos del workspace no son JSON legible: {error}")


def build_packages(metadata):
    """Los paquetes del workspace y el grafo de dependencias entre ellos."""
    packages = [Package(raw) for raw in metadata["packages"]]
    by_manifest = {package.manifest_path: package for package in packages}

    for raw, package in zip(metadata["packages"], packages):
        for dependency in raw["dependencies"]:
            if dependency["name"] == POLICY_ENGINE:
                package.speaks_policy = True
            path = dependency.get("path")
            if not path:
                # Una dependencia del registro no es un paquete de este
                # workspace: no puede arrastrar a nadie de aqui.
                continue
            dependency_package = by_manifest.get(os.path.join(path, "Cargo.toml"))
            if dependency_package is not None and dependency_package.name != package.name:
                package.depends_on.add(dependency_package.name)

    return packages


def dependents_of(packages):
    """Quien depende de cada paquete, segun el grafo de los metadatos."""
    dependents = {package.name: set() for package in packages}
    for package in packages:
        for dependency in package.depends_on:
            if dependency in dependents:
                dependents[dependency].add(package.name)
    return dependents


# ───────────────────────── las causas ─────────────────────────


def detect_causes(files, packages, root):
    """Que ha cambiado, clasificado por causa.

    Una causa es la razon por la que se elige un gate. Sin causa no hay gate,
    y un cambio que no se clasifica se declara explicitamente en vez de
    ignorarse en silencio.
    """
    causes = []

    def add(name, matched, reason):
        if matched:
            causes.append({"cause": name, "files": sorted(matched), "reason": reason})

    owned = {}
    for path in files:
        absolute = os.path.normpath(os.path.join(root, path))
        for package in packages:
            if package.owns(absolute):
                owned.setdefault(package.name, []).append(path)
                break
        else:
            # Ficheros incluidos en tiempo de compilacion: el miembro mas
            # especifico (directorio mas largo) que no es la raiz.
            candidates = [
                package
                for package in packages
                if os.path.normpath(package.directory) != os.path.normpath(root)
                and package.owns_asset(absolute)
            ]
            if candidates:
                best = max(candidates, key=lambda package: len(package.directory))
                owned.setdefault(best.name, []).append(path)

    add(
        "lockfile",
        [path for path in files if path == "Cargo.lock"],
        "Cargo.lock cambio: las dependencias de cualquier paquete pueden haber cambiado",
    )
    add(
        "workspace-manifest",
        [path for path in files if path == "Cargo.toml"],
        "el manifiesto del workspace cambio: los miembros y sus dependencias pueden haber cambiado",
    )
    add(
        "code",
        sorted(path for paths in owned.values() for path in paths),
        "el codigo de un paquete del workspace cambio",
    )
    add(
        "policy",
        [path for path in files if path.endswith(".cedar")],
        "una politica Cedar cambio: los paquetes que la evaluan tienen que volver a probarse",
    )
    add(
        "config",
        [
            path
            for path in files
            if path.startswith("config/") and not path.endswith(".cedar")
        ],
        "la configuracion cambio: la API la carga al arrancar",
    )
    add(
        "openapi",
        [path for path in files if path.startswith("docs/openapi/")],
        "el contrato de la API cambio: la API lo sirve y el gate comprueba que valida",
    )
    add(
        "frontend",
        [path for path in files if path.startswith("frontend/")],
        "el frontend cambio: sus componentes tienen que seguir pasando",
    )
    add(
        "deploy",
        [path for path in files if is_deploy_file(path)],
        "el despliegue cambio (compose, Containerfile o Garage): el smoke con un runtime real "
        "es lo unico que lo verifica",
    )
    add(
        "chart",
        [path for path in files if is_chart_file(path)],
        "el chart de Helm cambio: sus contratos de manifiestos se comprueban renderizando",
    )
    add(
        "pipeline",
        [path for path in files if path == "pipeline.kts"],
        "la pipeline cambio: la segmentacion de las suites cambio y su guardian la comprueba",
    )
    add(
        "toolchain",
        [path for path in files if is_toolchain_file(path)],
        "global toolchain/workspace configuration changed: escalating fail-closed to all workspace crates",
    )
    add(
        "scripts",
        [path for path in files if is_python_ci_script(path)],
        "local CI planner or cost-history scripts changed: Python contract tests must run",
    )

    classified = set()
    for cause in causes:
        classified.update(cause["files"])
    unclassified = [path for path in files if path not in classified]
    orphan_sources = sorted(path for path in unclassified if path.endswith(".rs"))
    if orphan_sources:
        fail(
            "hay ficheros .rs que no son de ningun paquete del workspace y no se sabe que gate "
            "los prueba: " + ", ".join(orphan_sources)
        )
    doc_files = sorted(path for path in unclassified if is_non_executable_doc(path))
    unknown_files = sorted(path for path in unclassified if not is_non_executable_doc(path))
    add(
        "docs",
        doc_files,
        "non-executable documentation or VCS metadata files: declared explicitly, no code gates required",
    )
    add(
        "unclassified",
        unknown_files,
        "unclassified non-documentation files changed: escalating fail-closed to all workspace crates "
        "to avoid false green (" + ", ".join(unknown_files) + ")",
    )

    return causes, owned


# ───────────────────────── el plan ─────────────────────────


def _package_isolation(package, target_to_suite):
    """Determine if a package's test targets are all isolated or require exclusive serialization."""
    test_targets = [
        target["name"]
        for target in package.targets
        if "test" in target["kind"]
    ]
    shared_resources = set()
    exclusive = False
    for target_name in test_targets:
        info = classify_target_resources(target_name, target_to_suite)
        if not info["parallelizable"]:
            exclusive = True
            shared_resources.update(info["shared_resources"])
    if exclusive:
        return {
            "isolation": "exclusive",
            "parallelizable": False,
            "shared_resources": sorted(shared_resources),
            "test_threads": 1,
        }
    return {
        "isolation": "isolated",
        "parallelizable": True,
        "shared_resources": [],
        "test_threads": None,
    }


def _gate_isolation(kind, package_obj, target_name, target_to_suite):
    """Return resource-isolation metadata for a gate."""
    if kind in ("fmt", "clippy", "openapi", "scripts", "frontend"):
        return {
            "isolation": "isolated",
            "parallelizable": True,
            "shared_resources": [],
            "test_threads": None,
        }
    if kind == "compose":
        return {
            "isolation": "exclusive",
            "parallelizable": False,
            "shared_resources": ["podman", "ports"],
            "test_threads": 1,
        }
    if kind == "helm":
        return {
            "isolation": "exclusive",
            "parallelizable": False,
            "shared_resources": ["helm", "ports"],
            "test_threads": 1,
        }
    if target_name:
        info = classify_target_resources(target_name, target_to_suite)
        return {
            "isolation": info["isolation"],
            "parallelizable": info["parallelizable"],
            "shared_resources": info["shared_resources"],
            "test_threads": info["test_threads"],
        }
    if package_obj is not None:
        return _package_isolation(package_obj, target_to_suite)
    return {
        "isolation": "exclusive",
        "parallelizable": False,
        "shared_resources": ["unknown_shared_state"],
        "test_threads": 1,
    }


def _build_compile_plan(gates):
    """Group cargo test gates sharing the default profile/features into one compile-once step."""
    packages = []
    narrow_targets = []
    covered_gates = []

    for gate in gates:
        cmd = gate.get("command", "")
        if not cmd.startswith("cargo test "):
            continue
        covered_gates.append(gate["gate"])
        narrow = re.match(r"^cargo test -p (\S+) --test (\S+)$", cmd)
        if narrow:
            narrow_targets.append((narrow.group(1), narrow.group(2)))
        elif gate.get("package"):
            if gate["package"] not in packages:
                packages.append(gate["package"])

    if not covered_gates:
        return []

    args = ["cargo", "test", "--no-run"]
    for pkg in sorted(packages):
        args.extend(["-p", pkg])
    for pkg, target in sorted(set(narrow_targets)):
        if pkg not in packages:
            args.extend(["-p", pkg, "--test", target])

    return [
        {
            "group": "default-profile",
            "features": "default",
            "profile": "test",
            "command": " ".join(args),
            "gates": covered_gates,
        }
    ]


def build_plan(args, files):
    root = os.path.abspath(args.root)
    metadata = load_metadata(root)
    packages = build_packages(metadata)
    by_name = {package.name: package for package in packages}
    dependents = dependents_of(packages)

    pipeline_suites = parse_pipeline_suites(root)
    target_to_suite = {}
    for suite_name, targets in pipeline_suites.items():
        for target_name in targets:
            target_to_suite[target_name] = suite_name

    # Root package composes the service and loads configuration / OpenAPI.
    root_package = None
    for package in packages:
        if os.path.normpath(package.manifest_path) == os.path.normpath(
            os.path.join(root, "Cargo.toml")
        ):
            root_package = package
            break

    causes, owned = detect_causes(files, packages, root)
    cause_names = {cause["cause"] for cause in causes}
    cause_by_name = {cause["cause"]: cause for cause in causes}

    scope = {}

    def entry_for(package_name):
        if package_name is None:
            return None
        return scope.setdefault(
            package_name, {"direct": False, "graph": False, "reasons": []}
        )

    def add_reason(package_name, kind, text):
        entry = entry_for(package_name)
        if entry is not None:
            entry["reasons"].append({"kind": kind, "text": text})

    for package_name, paths in sorted(owned.items()):
        entry = entry_for(package_name)
        entry["direct"] = True
        add_reason(package_name, "direct", ", ".join(sorted(paths)))

    origin = {}
    frontier = [(name, name) for name in sorted(owned)]
    while frontier:
        current, origin_pkg = frontier.pop(0)
        for dependent in sorted(dependents.get(current, ())):
            if dependent in origin or dependent in owned:
                continue
            origin[dependent] = (current, origin_pkg)
            frontier.append((dependent, origin_pkg))
    for dependent, (_, origin_pkg) in sorted(origin.items()):
        add_reason(dependent, "dependent", f"depende de {origin_pkg}, cuyo codigo cambio")

    # Fail-closed global escalation for lockfile, workspace manifest, toolchain,
    # unclassified non-doc files, or explicit full mode.
    escalation_reasons = []
    if "lockfile" in cause_names:
        escalation_reasons.append("Cargo.lock cambio")
    if "workspace-manifest" in cause_names:
        escalation_reasons.append("el manifiesto del workspace cambio")
    if "toolchain" in cause_names:
        tc_files = ", ".join(cause_by_name["toolchain"]["files"])
        escalation_reasons.append(f"global toolchain config changed ({tc_files})")
    if "unclassified" in cause_names:
        unk_files = ", ".join(cause_by_name["unclassified"]["files"])
        escalation_reasons.append(f"unclassified files changed ({unk_files}): fail-closed escalation")
    requested_mode = getattr(args, "mode", "selective")
    if requested_mode == "full":
        escalation_reasons.append("full mode explicitly requested")

    if escalation_reasons:
        joined_reason = "; ".join(escalation_reasons)
        for package in packages:
            entry = entry_for(package.name)
            entry["graph"] = True
            add_reason(package.name, "global", joined_reason)

    # Configuration and API contract are loaded/served by the root API package.
    if "config" in cause_names:
        add_reason(
            root_package.name if root_package else None,
            "api",
            "la configuracion cambio",
        )
    if "openapi" in cause_names:
        add_reason(
            root_package.name if root_package else None,
            "api",
            "el contrato de la API cambio",
        )

    # Cedar policies affect packages that evaluate Cedar and the root API.
    if "policy" in cause_names:
        for package in packages:
            if package.speaks_policy:
                add_reason(package.name, "policy", "una politica Cedar cambio")
        add_reason(
            root_package.name if root_package else None,
            "api",
            "una politica Cedar cambio",
        )

    # ── gates ──

    gates = []

    def add_gate(gate, kind, package, command, reason, target_name=None):
        pkg_obj = by_name.get(package) if package else None
        isolation = _gate_isolation(kind, pkg_obj, target_name, target_to_suite)
        gates.append(
            {
                "gate": gate,
                "kind": kind,
                "package": package,
                "command": command,
                "reason": reason,
                "compile_group": "default-profile" if command.startswith("cargo test ") else None,
                **isolation,
            }
        )

    for package_name in sorted(scope):
        package = by_name.get(package_name)
        if package is None:
            continue
        entry = scope[package_name]
        reasons = entry["reasons"]

        def text_of(kind):
            for reason in reasons:
                if reason["kind"] == kind:
                    return reason["text"]
            return ""

        specific = next(
            (reason for reason in reasons if reason["kind"] in ("direct", "dependent", "api", "policy")),
            reasons[0] if reasons else None,
        )
        test_reason = (
            f"el codigo de {package_name} cambio ({specific['text']})"
            if specific and specific["kind"] == "direct"
            else specific["text"] if specific
            else "el paquete esta en el alcance"
        )

        if entry["direct"]:
            if args.fmt:
                add_gate(
                    f"fmt:{package_name}",
                    "fmt",
                    package_name,
                    f"cargo fmt -p {package_name} -- --check",
                    f"el codigo de {package_name} cambio ({text_of('direct')}): el formato tiene que "
                    "ser el del repositorio",
                )
            if args.clippy:
                add_gate(
                    f"clippy:{package_name}",
                    "clippy",
                    package_name,
                    f"cargo clippy -p {package_name} --all-targets -- -D warnings",
                    f"el codigo de {package_name} cambio ({text_of('direct')}): los avisos se "
                    "comprueban sobre el codigo nuevo",
                )
        elif entry["graph"]:
            if args.clippy:
                add_gate(
                    f"clippy:{package_name}",
                    "clippy",
                    package_name,
                    f"cargo clippy -p {package_name} --all-targets -- -D warnings",
                    f"{text_of('global')}: las versiones nuevas pueden traer avisos nuevos",
                )

        if args.tests and (reasons or entry["graph"]):
            add_gate(
                f"test:{package_name}",
                "test",
                package_name,
                f"cargo test -p {package_name}",
                f"{test_reason}: sus pruebas pueden cambiar de resultado",
            )

    # Repository-level gates.
    if "openapi" in cause_names or args.force_openapi:
        add_gate(
            OPENAPI_GATE,
            "openapi",
            None,
            "bash scripts/check-openapi.sh",
            "el contrato de la API cambio: el gate comprueba que valida y que el bundle "
            "versionado esta en sincronia",
        )
    if "frontend" in cause_names:
        add_gate(
            FRONTEND_GATE,
            "frontend",
            None,
            "cd frontend && npm test",
            "el frontend cambio: sus componentes tienen que seguir pasando",
        )
        # The fixture of the console is a second truth about the matrix of
        # capabilities, and the guard that ties it to the backend is a test of
        # this package. No Rust package owns a file of the frontend, so without
        # this gate the guard would not run on a change of the fixture and the
        # drift it watches could slip through.
        if root_package is not None and any(
            target["name"] == CONSOLE_FIXTURE_GATE and "test" in target["kind"]
            for target in root_package.targets
        ):
            add_gate(
                CONSOLE_FIXTURE_GATE,
                "test",
                root_package.name,
                f"cargo test -p {root_package.name} --test {CONSOLE_FIXTURE_GATE}",
                "el frontend cambio: el fixture de la consola esta atado a la verdad "
                "del backend y su guarda tiene que seguir verde",
                target_name=CONSOLE_FIXTURE_GATE,
            )
    if "deploy" in cause_names:
        add_gate(
            COMPOSE_GATE,
            "compose",
            None,
            "bash scripts/compose-smoke.sh",
            "el despliegue cambio: el smoke arranca los perfiles compose con podman y comprueba "
            "que el perfil externo falla cerrado (exit 77 = NOT_RUN, nunca verde)",
        )
    if "chart" in cause_names:
        add_gate(
            HELM_GATE,
            "helm",
            None,
            "bash scripts/test-helm-chart.sh",
            "el chart cambio: render de los perfiles, empaquetado reproducible y el bootstrap de "
            "Garage contra un doble local (exit 77 = NOT_RUN, nunca verde)",
        )
    if "scripts" in cause_names:
        add_gate(
            SCRIPTS_GATE,
            "scripts",
            None,
            "python3 -m unittest discover -s scripts -p 'test_*.py'",
            "local CI planner/history scripts changed: Python contract tests must pass",
        )
        script_files = set(cause_by_name["scripts"]["files"])
        if "scripts/test-affected.py" in script_files and root_package is not None:
            if any(
                target["name"] == "test_affected_selection" and "test" in target["kind"]
                for target in root_package.targets
            ):
                add_gate(
                    "test_affected_selection",
                    "test",
                    root_package.name,
                    f"cargo test -p {root_package.name} --test test_affected_selection",
                    "scripts/test-affected.py changed: planner selection contract must pass",
                    target_name="test_affected_selection",
                )
    if "pipeline" in cause_names:
        if root_package is not None and any(
            target["name"] == CI_SUITES_GATE and "test" in target["kind"]
            for target in root_package.targets
        ):
            add_gate(
                CI_SUITES_GATE,
                "ci_suites",
                root_package.name,
                f"cargo test -p {root_package.name} --test {CI_SUITES_GATE}",
                "la pipeline cambio: la segmentacion de las suites cambio y su guardian la "
                "comprueba en los dos sentidos",
                target_name=CI_SUITES_GATE,
            )

    # Strict deduplication: no gate or target is ever scheduled twice.
    gates, subsumed_gates = deduplicate_gates(gates)

    # Preserve `package: None` for the standalone `ci_suites` gate in TSV/JSON
    # when not subsumed, keeping compatibility with existing consumers.
    for gate in gates:
        if gate["gate"] == CI_SUITES_GATE and gate["kind"] == "ci_suites":
            gate["package"] = None

    # Build deduplicated target inventory across all scheduled test gates.
    raw_targets = []
    for gate in gates:
        cmd = gate.get("command", "")
        if not cmd.startswith("cargo test "):
            continue
        narrow = re.match(r"^cargo test -p (\S+) --test (\S+)$", cmd)
        if narrow:
            pkg_name, target_name = narrow.group(1), narrow.group(2)
            info = classify_target_resources(target_name, target_to_suite)
            raw_targets.append(
                {
                    "package": pkg_name,
                    "target": target_name,
                    "gate": gate["gate"],
                    "reason": gate["reason"],
                    **info,
                }
            )
        elif gate.get("package") and gate["package"] in by_name:
            pkg = by_name[gate["package"]]
            pkg_test_targets = sorted(
                t["name"] for t in pkg.targets if "test" in t["kind"]
            )
            if not pkg_test_targets:
                raw_targets.append(
                    {
                        "package": pkg.name,
                        "target": "lib",
                        "gate": gate["gate"],
                        "reason": gate["reason"],
                        "suite": "fast (unit and contract)",
                        "isolation": "isolated",
                        "parallelizable": True,
                        "shared_resources": [],
                        "test_threads": None,
                    }
                )
            for target_name in pkg_test_targets:
                info = classify_target_resources(target_name, target_to_suite)
                raw_targets.append(
                    {
                        "package": pkg.name,
                        "target": target_name,
                        "gate": gate["gate"],
                        "reason": gate["reason"],
                        **info,
                    }
                )
    selected_targets = deduplicate_targets(raw_targets)
    compile_plan = _build_compile_plan(gates)

    execution_mode = "full" if escalation_reasons else "selective"
    lanes = {
        "parallel_isolated": [g["gate"] for g in gates if g.get("parallelizable")],
        "serial_exclusive": [g["gate"] for g in gates if not g.get("parallelizable")],
    }

    affected = []
    for package_name in sorted(scope):
        package = by_name.get(package_name)
        if package is None:
            continue
        entry = scope[package_name]
        reasons = entry["reasons"]
        specific = next(
            (reason for reason in reasons if reason["kind"] in ("direct", "dependent", "api", "policy")),
            reasons[0] if reasons else None,
        )
        affected.append(
            {
                "name": package_name,
                "scope": specific["kind"] if specific else "global",
                "reason": specific["text"] if specific else "",
                "has_test_targets": package.has_tests,
            }
        )

    return {
        "schema": SCHEMA,
        "root": root,
        "execution_mode": execution_mode,
        "escalation_reasons": escalation_reasons,
        "repository": {
            "root": root,
            "commit": args.commit,
            "branch": args.branch,
            "base": {
                "requested": args.base_requested,
                "commit": args.base_commit,
                "merge_base": args.merge_base,
            },
        },
        "causes": causes,
        "affected_crates": affected,
        "gates": gates,
        "deduplicated_gates": subsumed_gates,
        "selected_targets": selected_targets,
        "compile_plan": compile_plan,
        "lanes": lanes,
    }


def cmd_plan(args):
    files = sorted({line.strip() for line in sys.stdin.read().splitlines() if line.strip()})
    plan = build_plan(args, files)

    with open(args.out, "w", encoding="utf-8") as handle:
        json.dump(plan, handle, indent=2, ensure_ascii=False)
        handle.write("\n")

    with open(args.tsv, "w", encoding="utf-8") as handle:
        for gate in plan["gates"]:
            handle.write(
                "\t".join(
                    [
                        gate["gate"],
                        gate["kind"],
                        # `-` and not an empty field: the shell reads the TSV with
                        # `IFS=$'\t' read`, and tab is whitespace there, so an empty
                        # package would collapse and shift command/reason (HSP-273).
                        gate["package"] or "-",
                        gate["command"],
                        gate["reason"],
                    ]
                )
                + "\n"
            )


def cmd_explain(args):
    with open(args.plan, encoding="utf-8") as handle:
        plan = json.load(handle)

    print("── modo de ejecucion ──")
    print(f"  modo: {plan.get('execution_mode', 'selective')}")
    for reason in plan.get("escalation_reasons") or []:
        print(f"  escalado: {reason}")

    print("── causas ──")
    if not plan["causes"]:
        print("  (ninguna: no hay ficheros cambiados)")
    for cause in plan["causes"]:
        print(f"  {cause['cause']:<20} {cause['reason']}")
        for path in cause["files"]:
            print(f"  {'':<20}   {path}")

    print("── paquetes afectados ──")
    if not plan["affected_crates"]:
        print("  (ninguno)")
    for crate in plan["affected_crates"]:
        print(f"  {crate['name']:<28} {crate['scope']:<11} {crate['reason']}")

    if plan.get("compile_plan"):
        print("── compile once ──")
        for group in plan["compile_plan"]:
            print(f"  {group['group']:<28} {group['command']}")

    print("── gates ──")
    if not plan["gates"]:
        print("  (ninguno: no hay nada que correr)")
    for gate in plan["gates"]:
        iso = gate.get("isolation", "exclusive")
        print(f"  {gate['gate']:<28} [{iso}] {gate['command']}")
        print(f"  {'':<28} porque {gate['reason']}")


UNKNOWN = "UNKNOWN"


def _number_or_unknown(raw):
    if raw is None or raw == "" or raw == UNKNOWN:
        return UNKNOWN
    try:
        return int(raw)
    except ValueError:
        return UNKNOWN


def read_phases(path):
    """Per-gate measured phases written by test-affected.sh (HSP-290).

    Rows are gate, phase, status, duration_ms, cpu_user_ms, cpu_sys_ms,
    max_rss_kib. A resource the host could not measure is UNKNOWN, never 0.
    """
    phases = {}
    if not path or not os.path.exists(path):
        return phases
    with open(path, encoding="utf-8") as handle:
        for line in handle:
            parts = line.rstrip("\n").split("\t")
            if len(parts) < 7:
                continue
            gate, phase, status, duration, user, sys_ms, rss = parts[:7]
            phases.setdefault(gate, []).append(
                {
                    "phase": phase,
                    "status": status,
                    "duration_ms": int(duration or 0),
                    "cpu_user_ms": _number_or_unknown(user),
                    "cpu_sys_ms": _number_or_unknown(sys_ms),
                    "max_rss_kib": _number_or_unknown(rss),
                }
            )
    return phases


def gate_resources(phases):
    """Gate-level CPU and RSS from its phases: UNKNOWN if any phase that ran is UNKNOWN."""
    measured = [phase for phase in phases if phase["status"] != "NOT_RUN"]
    if not measured:
        return {"cpu_user_ms": UNKNOWN, "cpu_sys_ms": UNKNOWN, "max_rss_kib": UNKNOWN}

    def total(key):
        values = [phase[key] for phase in measured]
        return UNKNOWN if any(value == UNKNOWN for value in values) else sum(values)

    rss_values = [phase["max_rss_kib"] for phase in measured]
    return {
        "cpu_user_ms": total("cpu_user_ms"),
        "cpu_sys_ms": total("cpu_sys_ms"),
        "max_rss_kib": UNKNOWN if any(v == UNKNOWN for v in rss_values) else max(rss_values),
    }


def cmd_report(args):
    with open(args.plan, encoding="utf-8") as handle:
        plan = json.load(handle)

    phase_rows = read_phases(getattr(args, "phases", None))

    results = {}
    if args.results and os.path.exists(args.results):
        with open(args.results, encoding="utf-8") as handle:
            for line in handle:
                line = line.rstrip("\n")
                if not line:
                    continue
                parts = line.split("\t")
                if len(parts) < 4:
                    continue
                gate, status, duration, exit_code = parts[0], parts[1], parts[2], parts[3]
                note = parts[4] if len(parts) > 4 else ""
                results[gate] = {
                    "status": status,
                    "duration_ms": int(duration or 0),
                    "exit_code": int(exit_code or 0),
                    "note": note,
                }

    compile_plan_entries = []
    compile_plan_duration = 0
    for group in plan.get("compile_plan", []):
        cp_entry = dict(group)
        cp_key = f"compile_plan:{group['group']}"
        cp_result = results.get(cp_key)
        if cp_result is not None:
            cp_entry["status"] = cp_result["status"]
            cp_entry["duration_ms"] = cp_result["duration_ms"]
            cp_entry["exit_code"] = cp_result["exit_code"]
            if cp_result["note"]:
                cp_entry["note"] = cp_result["note"]
            compile_plan_duration += cp_result["duration_ms"]
        cp_measured = phase_rows.get(cp_key)
        if cp_measured:
            cp_entry["phases"] = cp_measured
            cp_entry.update(gate_resources(cp_measured))
        compile_plan_entries.append(cp_entry)

    gates = []
    total_duration = compile_plan_duration
    for gate in plan["gates"]:
        result = results.get(gate["gate"])
        if result is None:
            status = "NOT_RUN"
            duration = 0
            exit_code = None
            note = "el gate no se ha ejecutado"
        else:
            status = result["status"]
            duration = result["duration_ms"]
            exit_code = result["exit_code"]
            note = result["note"]
        total_duration += duration
        entry = dict(gate)
        entry["status"] = status
        entry["duration_ms"] = duration
        entry["exit_code"] = exit_code
        if note:
            entry["note"] = note
        measured = phase_rows.get(gate["gate"])
        if measured:
            entry["phases"] = measured
            entry.update(gate_resources(measured))
        gates.append(entry)

    if any(gate["status"] == "FAIL" for gate in gates) or any(
        cp.get("status") == "FAIL" for cp in compile_plan_entries
    ):
        result = "FAIL"
    elif any(gate["status"] == "NOT_RUN" for gate in gates) or any(
        cp.get("status") == "NOT_RUN" for cp in compile_plan_entries
    ):
        # Un gate que no se ha ejecutado NO es un gate que ha pasado: un
        # NOT_RUN nunca cuenta como PASS.
        result = "NOT_RUN"
    elif gates:
        result = "PASS"
    else:
        result = "NOT_RUN"

    report = {
        "schema": SCHEMA,
        "mode": args.mode,
        "execution_mode": plan.get("execution_mode", "selective"),
        "escalation_reasons": plan.get("escalation_reasons", []),
        "result": result,
        "duration_ms": total_duration,
        "limits": args.limits,
        "repository": plan["repository"],
        "causes": plan["causes"],
        "affected_crates": plan["affected_crates"],
        "gates": gates,
        "deduplicated_gates": plan.get("deduplicated_gates", []),
        "selected_targets": plan.get("selected_targets", []),
        "compile_plan": compile_plan_entries,
        "lanes": plan.get("lanes", {}),
    }
    wall_duration_ms = getattr(args, "wall_duration_ms", None)
    if wall_duration_ms is not None:
        report["wall_duration_ms"] = int(wall_duration_ms)
    with open(args.out, "w", encoding="utf-8") as handle:
        json.dump(report, handle, indent=2, ensure_ascii=False)
        handle.write("\n")

    print(f"── informe ──")
    print(f"  modo: {args.mode}")
    print(f"  resultado: {result}")
    print(f"  gates: {len(gates)} ({sum(1 for g in gates if g['status'] == 'PASS')} pass, "
          f"{sum(1 for g in gates if g['status'] == 'FAIL')} fail, "
          f"{sum(1 for g in gates if g['status'] == 'NOT_RUN')} not_run)")
    print(f"  informe: {args.out}")

    if args.mode == "plan":
        # Un plan no ejecuta nada: sus NOT_RUN son por construccion y no un
        # fallo. Contrato deliberado: el modo plan sale con 0.
        return 0
    if result == "PASS":
        return 0
    if result == "FAIL":
        print("  hay gates que han fallado: lo afectado NO esta en verde", file=sys.stderr)
        return 1
    if not gates:
        # No habia nada que correr: no es un resultado, y no se ha afirma
        # ninguna vez que lo este.
        print("  no habia gates que correr: no se ha ejecutado ninguna prueba", file=sys.stderr)
        return 0
    print("  hay gates que NO se han ejecutado: un NOT_RUN no es un PASS", file=sys.stderr)
    return 1


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    subparsers = parser.add_subparsers(dest="command", required=True)

    plan = subparsers.add_parser("plan", help="calcula el plan de lo afectado")
    plan.add_argument("--root", required=True)
    plan.add_argument("--base-requested", default="main")
    plan.add_argument("--base-commit", default="")
    plan.add_argument("--merge-base", default="")
    plan.add_argument("--commit", default="")
    plan.add_argument("--branch", default="")
    plan.add_argument("--fmt", type=int, default=1)
    plan.add_argument("--clippy", type=int, default=1)
    plan.add_argument("--tests", type=int, default=1)
    plan.add_argument("--force-openapi", type=int, default=0)
    plan.add_argument("--mode", choices=("selective", "full"), default="selective")
    plan.add_argument("--out", required=True)
    plan.add_argument("--tsv", required=True)
    plan.set_defaults(handler=cmd_plan)

    explain = subparsers.add_parser("explain", help="imprime el plan")
    explain.add_argument("--plan", required=True)
    explain.set_defaults(handler=cmd_explain)

    report = subparsers.add_parser("report", help="escribe el informe JSON")
    report.add_argument("--plan", required=True)
    report.add_argument("--results", default="")
    report.add_argument("--phases", default="")
    report.add_argument("--wall-duration-ms", type=int, default=None)
    report.add_argument("--out", required=True)
    report.add_argument("--mode", default="run")
    report.add_argument("--limits", default="none")
    report.set_defaults(handler=cmd_report)

    args = parser.parse_args()
    code = args.handler(args)
    sys.exit(code or 0)


if __name__ == "__main__":
    main()
