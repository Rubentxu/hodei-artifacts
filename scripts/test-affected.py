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
  1  el informe dice FAIL, NOT_RUN o BLOCKED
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
import contextlib
import sqlite3
import uuid
import hashlib
import json
import os
import re
import shlex
import shutil
import subprocess
import sys
import tempfile

SCHEMA = "hodei.test-affected/v1"
RECEIPT_SCHEMA = "hodei.execution-receipt/v3"
SHA256_HEX_RE = re.compile(r"^[0-9a-f]{64}$")

# Non-secret environment variables that can change a gate's behavior or oracle.
# Host/runner provenance (USER, HOME, PWD, session/agent markers) and secrets
# (passwords, tokens, keys) are deliberately excluded from receipt identity.
RELEVANT_ENV_BY_KIND = {
    "test": (
        "HODEI_GRAPH_IT_ENDPOINT",
        "HODEI_GRAPH_IT_SERVER_NAME",
        "HODEI_GRAPH_IT_CA",
        "HODEI_REQUIRE_IT",
        "HODEI_PACKSLIP_TOOLCHAIN",
        "RUSTUP_TOOLCHAIN",
        "RUSTFLAGS",
        "CARGO_BUILD_TARGET",
    ),
    "ci_suites": (
        "HODEI_GRAPH_IT_ENDPOINT",
        "HODEI_GRAPH_IT_SERVER_NAME",
        "HODEI_GRAPH_IT_CA",
        "HODEI_REQUIRE_IT",
        "HODEI_PACKSLIP_TOOLCHAIN",
        "RUSTUP_TOOLCHAIN",
        "RUSTFLAGS",
        "CARGO_BUILD_TARGET",
    ),
    "clippy": (
        "RUSTUP_TOOLCHAIN",
        "RUSTFLAGS",
        "CARGO_BUILD_TARGET",
    ),
    "fmt": (
        "RUSTUP_TOOLCHAIN",
    ),
    "compose": (
        "COMPOSE_FILE",
        "CONTAINER_HOST",
    ),
    "helm": (
        "HELM_NAMESPACE",
        "KUBECONFIG",
    ),
    "frontend": (
        "NODE_ENV",
    ),
}

# Directories a SELECTION cause binds its guarantees to, beyond the exact
# changed files: a cause that selected guarantees this run makes every
# receipt of the run answer for that input class (HSP-398 review: the
# planner's selection causes are relevant inputs — e.g. a Cedar policy the
# guarantee reads at runtime never moves the compiled artifact bytes, so
# without this overlay a policy change would not invalidate anything).
SELECTION_OVERLAY_DIRS = {
    "policy": ["config"],
    "config": ["config"],
    "openapi": ["docs/openapi"],
    "frontend": ["frontend"],
    "chart": ["charts"],
    "deploy": ["deploy/garage"],
}


def _selection_overlay_paths(plan, root):
    """The input paths every receipt of this plan must answer for.

    Built from the plan's own causes, ONLY the ones that select guarantees
    through inputs the per-gate binding cannot see: `code` is already bound
    per gate (package sources + artifact) and putting its files in the
    overlay would make any edit a global tripwire; `docs` selects no
    guarantee at all. Unclassified files (fail-closed escalation) enter
    verbatim: what could be anything must invalidate everything this run
    selected.
    """
    skip = {"code", "docs"}
    rels = []
    for cause in plan.get("causes", []):
        name = cause.get("cause")
        if name in skip:
            continue
        rels.extend(cause.get("files") or [])
        rels.extend(SELECTION_OVERLAY_DIRS.get(name, []))
        if name == "scripts":
            scripts_dir = os.path.join(root, "scripts")
            if os.path.isdir(scripts_dir):
                rels.extend(
                    os.path.join("scripts", n)
                    for n in sorted(os.listdir(scripts_dir))
                    if n.endswith(".py")
                )
        elif name == "pipeline":
            rels.append("pipeline.kts")
        elif name == "deploy":
            rels.append("Containerfile")
            rels.append("compose.env.example")
            if os.path.isdir(root):
                rels.extend(
                    n
                    for n in sorted(os.listdir(root))
                    if n.startswith("compose") and n.endswith((".yaml", ".yml"))
                )
    return rels

# Paths never hashed as gate inputs: build output, vendored dependencies,
# bytecode caches, and VCS metadata are not inputs of any declared guarantee.
HASH_SKIP_DIRECTORIES = frozenset({"target", "node_modules", "dist", ".git", "__pycache__"})

# The policy engine: packages depending on it evaluate Cedar policies.
POLICY_ENGINE = "cedar-policy"

# Directories that contain package code. `build.rs` lives at the package root.
CODE_DIRECTORIES = ("src", "tests", "benches", "examples")

# Special repository gates.
OPENAPI_GATE = "openapi"
FRONTEND_GATE = "frontend"
FRONTEND_TYPES_GATE = "frontend:type-check"
# The served OpenAPI contract is an input of the TypeScript consumer:
# frontend/package.json `check:api-types` (invoked by `type-check`) reads
# ../docs/openapi/served.json and compares the generated types against it.
OPENAPI_SERVED_JSON = "docs/openapi/served.json"
INSTALLER_GATE = "scripts:installer"
# These are the release inputs exercised by the offline installer shell suite.
INSTALLER_INPUTS = frozenset({
    "Cargo.toml", "scripts/install.sh", "scripts/test-install.sh",
    "scripts/generate-homebrew-formula.sh", "scripts/package-release.sh",
    "scripts/package-oci.sh",
})
CI_SUITES_GATE = "ci_suites"
COMPOSE_GATE = "compose-smoke"
HELM_GATE = "helm-chart"
SCRIPTS_GATE = "scripts:python"


def frontend_type_check_contract_inputs(root):
    """Repo-relative contract inputs the frontend type-check gate reads.

    The TypeScript consumer depends on the served OpenAPI contract:
    frontend/package.json `check:api-types` (invoked by `type-check`)
    reads ../docs/openapi/served.json and compares the generated types
    against it. The inputs are derived from that real package.json when
    present, so the selector follows the declared dependency instead of
    duplicating it silently; the served contract is always included,
    because with package.json absent or unreadable (fixtures) the unsafe
    direction would be to under-select the cheap type-check.
    """
    inputs = {OPENAPI_SERVED_JSON}
    try:
        with open(
            os.path.join(root, "frontend", "package.json"), encoding="utf-8"
        ) as handle:
            scripts = json.load(handle).get("scripts") or {}
    except (OSError, ValueError):
        return frozenset(inputs)
    for script_name in ("check:api-types", "generate:api-types"):
        for token in str(scripts.get(script_name) or "").split():
            if token.startswith("../") and token.endswith(".json"):
                normalized = os.path.normpath(os.path.join("frontend", token))
                inputs.add(normalized.replace(os.sep, "/"))
    return frozenset(inputs)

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


def _without_line_comments(text):
    """El texto sin comentarios de linea, respetando los literales.

    Una linea comentada del pipeline no asigna ningun target: contarla
    dejaria pasar como asignado un target que solo existe en un comentario.
    El `//` dentro de un literal (`"https://..."`) no abre comentario.
    """
    kept = []
    for line in text.splitlines():
        end = len(line)
        in_string = False
        escaped = False
        index = 0
        while index < len(line):
            character = line[index]
            if in_string:
                if escaped:
                    escaped = False
                elif character == "\\":
                    escaped = True
                elif character == '"':
                    in_string = False
            elif character == '"':
                in_string = True
            elif character == "/" and line[index + 1 : index + 2] == "/":
                end = index
                break
            index += 1
        kept.append(line[:end])
    return "\n".join(kept)


def parse_pipeline_suites(root):
    """Parse stage -> test target list from pipeline.kts when present."""
    pipeline_path = os.path.join(root, "pipeline.kts")
    if not os.path.isfile(pipeline_path):
        return {}
    try:
        with open(pipeline_path, encoding="utf-8") as handle:
            text = _without_line_comments(handle.read())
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


def workspace_test_targets(metadata):
    """Los nombres de los targets `test` de todos los miembros del workspace.

    Se derivan de los metadatos de Cargo (`load_metadata`), no de una lista
    escrita a mano: un target nuevo entra en el inventario el momento en
    que nace, y si ninguna fase lo nombra el chequeo de inventario lo
    declara omitido antes de compilar nada.
    """
    owners = {}
    for package in metadata.get("packages", []):
        for target in package.get("targets", []):
            if "test" in target.get("kind", []):
                owners.setdefault(target["name"], set()).add(package.get("name", "?"))
    collided = sorted(name for name, packages in owners.items() if len(packages) > 1)
    if collided:
        # Dos paquetes con el mismo nombre de target: una sola mencion en
        # el pipeline "satisfaria" a ambos en silencio. Es un fallo
        # ruidoso, no un inventario mas corto.
        raise DuplicateTestTargetNamesError(collided)
    if not owners:
        raise ValueError(
            "el workspace no define ningun target test: sin inventario no "
            "hay nada que contrastar y el chequeo no puede pasar"
        )
    return set(owners)


class DuplicateTestTargetNamesError(ValueError):
    """Nombres de target test definidos por mas de un paquete del workspace."""

    def __init__(self, names):
        self.names = sorted(names)
        super().__init__(
            "nombres de target test definidos por mas de un paquete: "
            + ", ".join(self.names)
        )


def _check_pipeline_suite_inventory(metadata, suites):
    """Abortar si el pipeline no nombra cada target test exactamente una vez.

    Es el mismo contraste que el paso `validate:suite-inventory` del modo
    full, aplicado al inicio de la planificacion (selectiva incluida):
    sin este corte el flujo selectivo compilaba y pasaba gates con un
    reparto incompleto. Falla con el detalle por clase antes de que exista
    plan, gate o lane alguno.
    """
    try:
        inventory = workspace_test_targets(metadata)
    except ValueError as error:
        fail(
            "el inventario de targets del workspace no es usable: "
            f"{error}; la planificacion se aborta antes de compilar"
        )
    problems = pipeline_suite_inventory_problems(suites, inventory)
    if any(problems.values()):
        detail = "; ".join(
            f"{kind}: {','.join(problems[kind])}"
            for kind in ("missing", "duplicated", "nonexistent")
            if problems[kind]
        )
        fail(
            "pipeline.kts no nombra cada target test del workspace exactamente "
            f"una vez ({detail}); la planificacion se aborta antes de compilar"
        )


def pipeline_suite_inventory_problems(suites, inventory):
    """Contraste entre las fases del pipeline y el inventario del workspace.

    Devuelve tres listas ordenadas: `missing` (targets del workspace que
    ninguna fase nombra: dejarian de ejecutarse en silencio), `duplicated`
    (targets nombrados mas de una vez entre todas las fases) y
    `nonexistent` (targets que una fase nombra y no existen en el
    workspace). Vacio en las tres: cada target aparece exactamente una vez.
    """
    counts = {}
    for targets in suites.values():
        for name in targets:
            counts[name] = counts.get(name, 0) + 1
    inventory = set(inventory)
    return {
        "missing": sorted(inventory - counts.keys()),
        "duplicated": sorted(name for name, count in counts.items() if count > 1),
        "nonexistent": sorted(counts.keys() - inventory),
    }


def cmd_check_pipeline_suites(args):
    """Comprobar que cada target test del workspace tiene exactamente una fase.

    Es el paso `validate:suite-inventory` del pipeline: corre antes de
    clippy y de compilar las pruebas, y deriva el inventario de los
    metadatos del workspace. Sale 1 si hay omitidos, duplicados o
    inexistentes; los metadatos ilegibles son el fallo cerrado de
    `load_metadata` (exit 2), nunca un pase.
    """
    root = os.path.abspath(args.root)
    suites = parse_pipeline_suites(root)
    try:
        inventory = workspace_test_targets(load_metadata(root))
    except DuplicateTestTargetNamesError as error:
        print(f"FAIL\tcollided\t{','.join(error.names)}", file=sys.stderr)
        print(
            "dos paquetes definen el mismo target test: una sola mencion en "
            "el pipeline no puede acreditar a ambos (check-pipeline-suites)",
            file=sys.stderr,
        )
        return 1
    except ValueError as error:
        print(f"FAIL\tinventory\t{error}", file=sys.stderr)
        return 1
    problems = pipeline_suite_inventory_problems(suites, inventory)
    if any(problems.values()):
        for kind in ("missing", "duplicated", "nonexistent"):
            if problems[kind]:
                print(f"FAIL\t{kind}\t{','.join(problems[kind])}", file=sys.stderr)
        print(
            "pipeline.kts debe nombrar cada target test del workspace "
            "exactamente una vez (check-pipeline-suites)",
            file=sys.stderr,
        )
        return 1
    named = sum(len(targets) for targets in suites.values())
    print(f"OK\tpipeline-suites\t{named} targets exactamente una vez cada uno")
    return 0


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


def normalize_guarantee_status(raw_status):
    """Normalize gate or stage status values into PASS, FAIL, BLOCKED, or NOT_RUN."""
    upper = str(raw_status or "").strip().upper()
    if upper in ("PASS", "PASSED", "OK", "SUCCESS", "RECEIPT"):
        return "PASS"
    if upper in ("FAIL", "FAILED", "ERROR"):
        return "FAIL"
    if upper == "BLOCKED":
        return "BLOCKED"
    return "NOT_RUN"


def evaluate_delivery_verdict(
    guarantees,
    *,
    extra_failed=False,
    mode="run",
    strict_delivery=True,
):
    """Compute the unified delivery verdict shared by selective and full modes.

    A mandatory guarantee that is NOT_RUN never accredits delivery. Declared
    optional guarantees (mandatory=False) that are NOT_RUN are recorded as
    legitimate omissions and do not block unrelated guarantees. Any explicit
    failure always yields FAIL and exit code 1 (except in plan mode).

    BLOCKED means the command was attempted and the environment prevented it
    (e.g. a bare exit 77 with no declared skip). A mandatory BLOCKED yields
    result BLOCKED, never PASS, and exit code 1 in run mode even without
    strict delivery: an environment block is not a delivery. An optional
    BLOCKED is recorded and does not block unrelated guarantees.
    """
    passed = []
    failed = []
    mandatory_not_run = []
    optional_not_run = []
    mandatory_blocked = []
    optional_blocked = []

    for item in guarantees:
        name = str(item.get("name") or item.get("gate") or item.get("stage") or "unknown")
        status = normalize_guarantee_status(item.get("status"))
        mandatory = bool(item.get("mandatory", True))
        if status == "FAIL":
            failed.append(name)
        elif status == "PASS":
            passed.append(name)
        elif status == "BLOCKED":
            if mandatory:
                mandatory_blocked.append(name)
            else:
                optional_blocked.append(name)
        elif mandatory:
            mandatory_not_run.append(name)
        else:
            optional_not_run.append(name)

    if failed or extra_failed:
        result = "FAIL"
        accredited = False
    elif mandatory_blocked:
        result = "BLOCKED"
        accredited = False
    elif mandatory_not_run:
        result = "NOT_RUN"
        accredited = False
    elif guarantees:
        result = "PASS"
        accredited = True
    else:
        result = "NOT_RUN"
        accredited = False

    if mode == "plan":
        exit_code = 0
    elif result == "FAIL":
        exit_code = 1
    elif result == "BLOCKED":
        exit_code = 1
    elif result == "NOT_RUN" and mandatory_not_run:
        exit_code = 1 if strict_delivery else 0
    else:
        exit_code = 0

    return {
        "result": result,
        "accredited": accredited,
        "strict_delivery": bool(strict_delivery),
        "passed": passed,
        "failed": failed,
        "mandatory_not_run": mandatory_not_run,
        "optional_not_run": optional_not_run,
        "mandatory_blocked": mandatory_blocked,
        "optional_blocked": optional_blocked,
        "exit_code": exit_code,
    }


def parse_cargo_test_command(command):
    """Parse package and target selectors from a cargo test command string."""
    raw = str(command or "").strip()
    try:
        tokens = shlex.split(raw)
    except ValueError:
        tokens = raw.split()

    if len(tokens) < 2 or tokens[0] != "cargo" or tokens[1] != "test":
        return {
            "is_cargo_test": False,
            "package": None,
            "lib": False,
            "bins": False,
            "bin_targets": [],
            "doc": False,
            "test_targets": [],
            "all_tests": False,
            "all_targets": False,
            "has_explicit_target_filter": False,
        }

    package = None
    lib = False
    bins = False
    bin_targets = []
    doc = False
    test_targets = []
    all_tests = False
    all_targets = False

    idx = 2
    while idx < len(tokens):
        tok = tokens[idx]
        if tok == "--":
            break
        if tok in ("-p", "--package") and idx + 1 < len(tokens):
            package = tokens[idx + 1]
            idx += 2
            continue
        if tok.startswith("--package="):
            package = tok.split("=", 1)[1]
            idx += 1
            continue
        if tok == "--lib":
            lib = True
            idx += 1
            continue
        if tok == "--bins":
            bins = True
            idx += 1
            continue
        if tok == "--bin" and idx + 1 < len(tokens):
            bin_targets.append(tokens[idx + 1])
            idx += 2
            continue
        if tok.startswith("--bin="):
            bin_targets.append(tok.split("=", 1)[1])
            idx += 1
            continue
        if tok == "--doc":
            doc = True
            idx += 1
            continue
        if tok == "--test" and idx + 1 < len(tokens):
            test_targets.append(tokens[idx + 1])
            idx += 2
            continue
        if tok.startswith("--test="):
            test_targets.append(tok.split("=", 1)[1])
            idx += 1
            continue
        if tok == "--tests":
            all_tests = True
            idx += 1
            continue
        if tok == "--all-targets":
            all_targets = True
            idx += 1
            continue
        idx += 1

    has_explicit_target_filter = (
        any((lib, bins, bin_targets, doc, test_targets))
        and not all_tests
        and not all_targets
    )
    return {
        "is_cargo_test": True,
        "package": package,
        "lib": lib,
        "bins": bins,
        "bin_targets": bin_targets,
        "doc": doc,
        "test_targets": test_targets,
        "all_tests": all_tests,
        "all_targets": all_targets,
        "has_explicit_target_filter": has_explicit_target_filter,
    }


def _source_closure(src_path):
    """(text, complete) for a target source file and its included modules.

    Follows `#[path = "..."]` attributes and `mod name;` declarations found
    in the included files (each file once): integration targets declare
    their harness in included modules (e.g. tests/support/), so the
    endpoint or container behaviour they need may only appear there.

    `complete` is False when a referenced file is missing or unreadable or
    an `include!(...)` was not followed: evidence found in such a partial
    closure cannot prove the target is local, so callers must stay
    conservative (declare resources) instead of pure.
    """
    seen = set()
    texts = []
    complete = True
    stack = [src_path] if src_path else []
    while stack:
        path = os.path.normpath(stack.pop())
        if path in seen:
            continue
        seen.add(path)
        if not os.path.isfile(path):
            complete = False
            continue
        try:
            with open(path, encoding="utf-8", errors="replace") as handle:
                text = handle.read()
        except OSError:
            complete = False
            continue
        texts.append(text)
        if re.search(r"\binclude!\s*\(", text):
            complete = False
        base = os.path.dirname(path)
        for rel in re.findall(r'#\[path\s*=\s*"([^"]+)"\]', text):
            stack.append(os.path.join(base, rel))
        for mod_name in re.findall(
            r"(?m)^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+([A-Za-z_][A-Za-z0-9_]*)\s*;",
            text,
        ):
            candidates = [
                os.path.join(base, mod_name + ".rs"),
                os.path.join(base, mod_name, "mod.rs"),
            ]
            existing = [cand for cand in candidates if os.path.isfile(cand)]
            if not existing:
                complete = False
            stack.extend(existing)
    return "\n".join(texts), complete


def classify_target_requirements(target_name, target_kind, src_path, target_to_suite):
    """Classify isolation and runtime requirements for one target of one package."""
    if target_kind in ("lib", "bin", "doc"):
        suite = "fast doctests" if target_kind == "doc" else "fast (unit and contract)"
        return {
            "target_kind": target_kind,
            "suite": suite,
            "isolation": "isolated",
            "parallelizable": True,
            "shared_resources": [],
            "test_threads": None,
            "pure": True,
            "required_env": [],
            "requires_dgraph": False,
            "requires_podman": False,
        }

    suite_name = target_to_suite.get(target_name)
    if suite_name is not None:
        base = classify_suite_resources(suite_name)
        if suite_name in ISOLATED_SUITES:
            return {
                "target_kind": "test",
                **base,
                "pure": True,
                "required_env": [],
                "requires_dgraph": False,
                "requires_podman": False,
            }
        if suite_name == "integration (dgraph)":
            return {
                "target_kind": "test",
                **base,
                "pure": False,
                "required_env": ["HODEI_GRAPH_IT_ENDPOINT"],
                "requires_dgraph": True,
                "requires_podman": True,
            }
        lower = target_name.lower()
        file_exists = bool(src_path and os.path.isfile(src_path))
        closure_text, closure_complete = (
            _source_closure(src_path) if file_exists else ("", False)
        )
        # A partial closure cannot prove the endpoint is unneeded: only a
        # complete one may clear it; otherwise fall back to the name.
        needs_ep = "HODEI_GRAPH_IT_ENDPOINT" in closure_text or (
            not closure_complete and any(tok in lower for tok in ("dgraph", "_it"))
        )
        return {
            "target_kind": "test",
            **base,
            "pure": False,
            "required_env": ["HODEI_GRAPH_IT_ENDPOINT"] if needs_ep else [],
            "requires_dgraph": needs_ep,
            "requires_podman": "podman" in base.get("shared_resources", []),
        }

    # Target is not listed in pipeline.kts (e.g. fixture repos or newly added tests).
    # Inspect only this target's own source closure, never unrelated package directories.
    lower = target_name.lower()
    file_exists = bool(src_path and os.path.isfile(src_path))
    closure, closure_complete = _source_closure(src_path) if file_exists else ("", False)
    src_has_ep = "HODEI_GRAPH_IT_ENDPOINT" in closure
    name_is_dgraph_it = any(tok in lower for tok in ("dgraph", "_it"))
    name_is_podman = any(
        tok in lower for tok in ("oci_e2e", "compose", "podman", "backup_restore", "ha_failover")
    )
    needs_ep = src_has_ep or (
        name_is_dgraph_it and not (file_exists and closure_complete)
    )

    if needs_ep:
        return {
            "target_kind": "test",
            "suite": "exclusive-inferred",
            "isolation": "exclusive",
            "parallelizable": False,
            "shared_resources": ["dgraph", "podman", "ports"],
            "test_threads": 1,
            "pure": False,
            "required_env": ["HODEI_GRAPH_IT_ENDPOINT"],
            "requires_dgraph": True,
            "requires_podman": True,
        }
    # Behaviour declared by the target's own sources wins over its name: a
    # local target (memory/loopback only) does not demand Podman just
    # because its name carries a suffix, and a target whose sources drive
    # containers demands it whatever it is called. The name only decides
    # when the sources are unavailable or declare neither behaviour
    # (conservative: widens to exclusive). A partial closure (a referenced
    # file missing/unreadable, include! not followed) proves nothing: an
    # incidental local token there never clears a target to pure.
    beh_podman = "podman" in closure.lower()
    beh_local = closure_complete and any(
        tok in closure for tok in ("InMemory", "in_memory", "127.0.0.1", "localhost")
    )
    name_suggests_integration = name_is_dgraph_it or name_is_podman
    if (
        beh_podman
        or (file_exists and not closure_complete)
        or (name_suggests_integration and not beh_local)
    ):
        return {
            "target_kind": "test",
            "suite": "exclusive-inferred",
            "isolation": "exclusive",
            "parallelizable": False,
            "shared_resources": ["dgraph", "podman", "ports"],
            "test_threads": 1,
            "pure": False,
            "required_env": [],
            "requires_dgraph": False,
            "requires_podman": True,
        }
    return {
        "target_kind": "test",
        "suite": "fast (unit and contract)",
        "isolation": "isolated",
        "parallelizable": True,
        "shared_resources": [],
        "test_threads": None,
        "pure": True,
        "required_env": [],
        "requires_dgraph": False,
        "requires_podman": False,
    }


def resolve_gate_targets(command, pkg_obj, target_to_suite):
    """Resolve the exact list of targets selected by a cargo test command."""
    parsed = parse_cargo_test_command(command)
    if not parsed["is_cargo_test"]:
        return []

    def _unique(entries):
        seen = set()
        unique = []
        for entry in entries:
            if entry["target"] not in seen:
                seen.add(entry["target"])
                unique.append(entry)
        return unique

    lib_targets = []
    bin_targets = []
    test_targets_by_name = {}
    if pkg_obj is not None:
        lib_targets = [
            t
            for t in pkg_obj.targets
            if any(k in ("lib", "rlib", "cdylib", "dylib", "proc-macro") for k in t["kind"])
        ]
        bin_targets = [t for t in pkg_obj.targets if "bin" in t["kind"]]
        test_targets_by_name = {
            t["name"]: t for t in pkg_obj.targets if "test" in t["kind"]
        }

    resolved = []
    if parsed["has_explicit_target_filter"]:
        if parsed["lib"]:
            src = lib_targets[0]["src_path"] if lib_targets else None
            resolved.append(
                {
                    "target": "lib",
                    **classify_target_requirements("lib", "lib", src, target_to_suite),
                }
            )
        if parsed["bins"]:
            if bin_targets:
                for bt in bin_targets:
                    resolved.append(
                        {
                            "target": f"bin:{bt['name']}",
                            **classify_target_requirements(
                                bt["name"], "bin", bt["src_path"], target_to_suite
                            ),
                        }
                    )
            else:
                resolved.append(
                    {
                        "target": "bins",
                        **classify_target_requirements("bins", "bin", None, target_to_suite),
                    }
                )
        for bname in parsed["bin_targets"]:
            bmeta = next((t for t in bin_targets if t["name"] == bname), None)
            resolved.append(
                {
                    "target": f"bin:{bname}",
                    **classify_target_requirements(
                        bname, "bin", bmeta["src_path"] if bmeta else None, target_to_suite
                    ),
                }
            )
        if parsed["doc"]:
            resolved.append(
                {
                    "target": "doc",
                    **classify_target_requirements("doc", "doc", None, target_to_suite),
                }
            )
        for tname in parsed["test_targets"]:
            tmeta = test_targets_by_name.get(tname)
            src = tmeta["src_path"] if tmeta else None
            resolved.append(
                {
                    "target": tname,
                    **classify_target_requirements(tname, "test", src, target_to_suite),
                }
            )
        return _unique(resolved)

    if pkg_obj is None:
        return []

    if lib_targets:
        resolved.append(
            {
                "target": "lib",
                **classify_target_requirements(
                    "lib", "lib", lib_targets[0]["src_path"], target_to_suite
                ),
            }
        )
    for tname in sorted(test_targets_by_name):
        src = test_targets_by_name[tname]["src_path"]
        resolved.append(
            {
                "target": tname,
                **classify_target_requirements(tname, "test", src, target_to_suite),
            }
        )
    # A bare `cargo test -p <pkg>` also runs every binary's own tests, so
    # the binaries belong to the selection even when lib/tests are present;
    # dropping them here would lose the binary (and its tests) from both
    # halves of a pure/integration split.
    for bt in bin_targets:
        resolved.append(
            {
                "target": f"bin:{bt['name']}",
                **classify_target_requirements(
                    bt["name"], "bin", bt["src_path"], target_to_suite
                ),
            }
        )
    return _unique(resolved)


def _build_target_command(package_name, targets):
    """Build a cargo test command targeting a specific list of resolved targets."""
    args = ["cargo", "test", "-p", package_name]
    has_lib = any(t["target_kind"] == "lib" for t in targets)
    bin_names = [
        t["target"].split(":", 1)[1]
        for t in targets
        if t["target_kind"] == "bin" and ":" in t["target"]
    ]
    test_names = sorted(t["target"] for t in targets if t["target_kind"] == "test")
    has_doc = any(t["target_kind"] == "doc" for t in targets)
    if has_doc and (has_lib or bin_names or test_names):
        # Cargo refuses to mix --doc with other target-selecting options:
        # fail clean through the planner channel, never drop the doctests
        # silently and never leak a traceback from the split.
        fail(
            "cargo no admite mezclar --doc con otros selectores de destino "
            f"al dividir el paquete {package_name}: cargo rechaza --doc "
            "combinado con cualquier otro selector; separalo en comandos distintos"
        )
    if has_doc:
        args.append("--doc")
    if has_lib:
        args.append("--lib")
    for bname in sorted(set(bin_names)):
        args.extend(["--bin", bname])
    for tname in test_names:
        args.extend(["--test", tname])
    return " ".join(args)


def compute_gate_requirements(gate, pkg_obj, target_to_suite, command_override=None):
    """Declare explicit target-scoped runtime requirements for a gate."""
    kind = gate.get("kind") or ""
    command = command_override if command_override is not None else (gate.get("command") or "")
    existing_req = gate.get("requirements") if isinstance(gate.get("requirements"), dict) else {}
    strict_require_it = bool(existing_req.get("strict_require_it", False))

    parsed = parse_cargo_test_command(command)
    if parsed["is_cargo_test"]:
        if parsed["doc"] and any((
            parsed["lib"], parsed["bins"], parsed["bin_targets"],
            parsed["test_targets"], parsed["all_tests"], parsed["all_targets"],
        )):
            # Same clean failure as in _build_target_command, on every
            # path: a pure-only --doc+--lib gate must not pass through as
            # a command cargo would reject at run time.
            fail(
                "cargo no admite mezclar --doc con otros selectores de destino "
                f"en el comando '{command}': cargo rechaza --doc combinado "
                "con cualquier otro selector; separalo en comandos distintos"
            )
        targets = resolve_gate_targets(command, pkg_obj, target_to_suite)
        pure_targets = [t["target"] for t in targets if t["pure"]]
        integration_targets = [t["target"] for t in targets if not t["pure"]]
        gated_targets = [t["target"] for t in targets if t["required_env"]]
        required_env = sorted({var for t in targets for var in t["required_env"]})
        requires_dgraph = any(t["requires_dgraph"] for t in targets)
        requires_podman = any(t["requires_podman"] for t in targets)
        pure = not integration_targets and not required_env

        if parsed["has_explicit_target_filter"]:
            if (
                parsed["lib"]
                and not parsed["test_targets"]
                and not parsed["bins"]
                and not parsed["bin_targets"]
                and not parsed["doc"]
            ):
                scope = "lib"
            elif (
                parsed["doc"]
                and not parsed["test_targets"]
                and not parsed["lib"]
                and not parsed["bins"]
                and not parsed["bin_targets"]
            ):
                scope = "doc"
            elif (
                (parsed["bins"] or parsed["bin_targets"])
                and not parsed["test_targets"]
                and not parsed["lib"]
                and not parsed["doc"]
            ):
                scope = "bin"
            else:
                scope = "target"
        else:
            scope = "package"

        result = {
            "scope": scope,
            "pure": pure,
            "required_env": required_env,
            "requires_dgraph": requires_dgraph,
            "requires_podman": requires_podman,
            "strict_require_it": strict_require_it,
            "pure_targets": pure_targets,
            "integration_targets": integration_targets,
            "gated_targets": gated_targets,
        }
        pkg_name = parsed["package"] or gate.get("package")
        if pkg_name and pure_targets and integration_targets:
            pure_objs = [t for t in targets if t["pure"]]
            int_objs = [t for t in targets if not t["pure"]]
            result["pure_command"] = _build_target_command(pkg_name, pure_objs)
            result["integration_command"] = _build_target_command(pkg_name, int_objs)
        return result

    if kind == "compose":
        return {
            "scope": "script",
            "pure": False,
            "required_env": [],
            "requires_dgraph": False,
            "requires_podman": True,
            "strict_require_it": strict_require_it,
            "pure_targets": [],
            "integration_targets": [],
            "gated_targets": [],
        }
    if kind == "helm":
        return {
            "scope": "script",
            "pure": False,
            "required_env": [],
            "requires_dgraph": False,
            "requires_podman": False,
            "strict_require_it": strict_require_it,
            "pure_targets": [],
            "integration_targets": [],
            "gated_targets": [],
        }
    return {
        "scope": "none",
        "pure": True,
        "required_env": [],
        "requires_dgraph": False,
        "requires_podman": False,
        "strict_require_it": strict_require_it,
        "pure_targets": [],
        "integration_targets": [],
        "gated_targets": [],
    }


def evaluate_gate_precondition(
    gate,
    *,
    by_name=None,
    target_to_suite=None,
    command_override=None,
    env=None,
):
    """Evaluate target-scoped precondition for a gate before compilation or execution.

    Returns (status, note) where status is one of OK, NOT_RUN, or FAIL.
    Pure targets (such as --lib or isolated integration tests of a mixed package)
    always evaluate to OK without requiring Dgraph or HODEI_REQUIRE_IT.
    When an integration target requires an absent environment variable (such as
    HODEI_GRAPH_IT_ENDPOINT), returns FAIL if HODEI_REQUIRE_IT=1 is set in the
    environment or strict_require_it is declared on the gate, and NOT_RUN otherwise.
    """
    env = os.environ if env is None else env
    by_name = by_name or {}
    target_to_suite = target_to_suite or {}

    base_command = gate.get("command") or ""
    effective_command = command_override if command_override is not None else base_command
    parsed = parse_cargo_test_command(effective_command)
    if not parsed["is_cargo_test"]:
        return ("OK", "")

    use_declared = (
        (command_override is None or command_override == base_command)
        and isinstance(gate.get("requirements"), dict)
        and "required_env" in gate["requirements"]
    )
    if use_declared:
        reqs = gate["requirements"]
    else:
        pkg_name = parsed["package"] or gate.get("package")
        pkg_obj = by_name.get(pkg_name) if pkg_name else None
        reqs = compute_gate_requirements(
            gate, pkg_obj, target_to_suite, command_override=effective_command
        )

    required_env = list(reqs.get("required_env") or [])
    missing_env = [var for var in required_env if not str(env.get(var) or "").strip()]
    if not missing_env:
        return ("OK", "")

    strict_require_it = (
        str(env.get("HODEI_REQUIRE_IT") or "").strip() == "1"
        or bool(reqs.get("strict_require_it", False))
    )
    missing_str = ", ".join(missing_env)
    pkg_label = parsed["package"] or gate.get("package") or gate.get("gate") or "unknown"
    gated = reqs.get("gated_targets") or reqs.get("integration_targets") or ["*_it"]
    targets_label = ", ".join(gated)

    if strict_require_it:
        return (
            "FAIL",
            f"HODEI_REQUIRE_IT=1 activo para {pkg_label} ({targets_label}) pero {missing_str} no esta definida",
        )
    return (
        "NOT_RUN",
        f"{missing_str} no esta definida: los targets de integracion ({targets_label}) de {pkg_label} se saltan a si mismos y no prueban nada",
    )


def classify_target_resources(target_name, target_to_suite):
    """Classify a single integration test target by its PipelineK suite or naming heuristic."""
    info = classify_target_requirements(target_name, "test", None, target_to_suite)
    return {
        "suite": info["suite"],
        "isolation": info["isolation"],
        "parallelizable": info["parallelizable"],
        "shared_resources": info["shared_resources"],
        "test_threads": info["test_threads"],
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
            merged_env = sorted(
                set(existing.get("required_env") or [])
                | set(item.get("required_env") or [])
            )
            if merged_env:
                existing["required_env"] = merged_env
                existing["pure"] = False
            if item.get("requires_dgraph"):
                existing["requires_dgraph"] = True
                existing["pure"] = False
            if item.get("requires_podman"):
                existing["requires_podman"] = True
                existing["pure"] = False
    for entry in ordered:
        entry["reason"] = "; ".join(entry["reasons"])
    return ordered


def deduplicate_gates(gates):
    """Deduplicate gates and subsume narrow test-target gates already covered by wider gates."""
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

    # Identify packages whose full test suite (`cargo test -p <pkg>`) is already scheduled,
    # as well as multi-target gates (e.g. split pure/it gates) covering specific targets.
    full_test_packages = {}
    target_coverers = {}
    for gate in deduped:
        if gate["kind"] != "test":
            continue
        parsed = parse_cargo_test_command(gate.get("command", ""))
        pkg_name = parsed["package"] or gate.get("package")
        if not parsed["is_cargo_test"] or not pkg_name:
            continue
        if not parsed["has_explicit_target_filter"]:
            full_test_packages[pkg_name] = gate
        elif len(parsed["test_targets"]) > 1 or parsed["lib"]:
            for tname in parsed["test_targets"]:
                target_coverers[(pkg_name, tname)] = gate

    # Second pass: drop narrow `--test <target>` gates already executed by a covering gate.
    final_gates = []
    for gate in deduped:
        parsed = parse_cargo_test_command(gate.get("command", ""))
        if (
            parsed["is_cargo_test"]
            and parsed["package"]
            and len(parsed["test_targets"]) == 1
            and not parsed["lib"]
            and not parsed["bins"]
            and not parsed["bin_targets"]
            and not parsed["doc"]
        ):
            pkg_name = parsed["package"]
            target_name = parsed["test_targets"][0]
            covering = full_test_packages.get(pkg_name) or target_coverers.get((pkg_name, target_name))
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
    # Distinguish a genuinely missing cargo from an environment/config
    # failure before running anything: both fail closed with exit 2 (the
    # code wrappers already consume), but only the first may be labelled
    # tool absence. A broad OSError catch would mislabel cwd/permission
    # errors as a missing tool.
    if shutil.which("cargo") is None:
        fail(
            "cargo no esta en el PATH: ausencia de herramienta, no fallo del "
            "producto; sin metadatos no se puede ejecutar ninguna seleccion "
            "(omision registrada, nunca verde)"
        )
    if not os.path.isdir(root):
        fail(
            "error de configuracion del entorno: el directorio del workspace "
            f"no existe ({root}); sin metadatos no se puede ejecutar ninguna "
            "seleccion (nunca verde)"
        )
    try:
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
    except FileNotFoundError as error:
        # cargo was on the PATH a moment ago: ENOENT at exec time is the
        # tool vanishing, still absence rather than a product failure.
        fail(
            "cargo no se pudo ejecutar: ausencia de herramienta, no fallo del "
            f"producto ({error}); sin metadatos no se puede ejecutar ninguna "
            "seleccion (omision registrada, nunca verde)"
        )
    except OSError as error:
        fail(
            "error de configuracion del entorno al ejecutar cargo para leer "
            f"los metadatos ({error}); sin metadatos no se puede ejecutar "
            "ninguna seleccion (nunca verde)"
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
        "installer",
        [path for path in files if path in INSTALLER_INPUTS],
        "release installer and packaging inputs require the offline shell suite",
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


def _isolation_from_targets(targets):
    """Aggregate isolation metadata from resolved target requirement entries."""
    shared_resources = set()
    exclusive = False
    for info in targets:
        if not info.get("parallelizable", False):
            exclusive = True
            shared_resources.update(info.get("shared_resources") or [])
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


def _package_isolation(package, target_to_suite):
    """Determine if a package's test targets are all isolated or require exclusive serialization."""
    test_targets = [
        target
        for target in package.targets
        if "test" in target["kind"]
    ]
    resolved = [
        classify_target_requirements(
            target["name"], "test", target.get("src_path"), target_to_suite
        )
        for target in test_targets
    ]
    return _isolation_from_targets(resolved)


def _gate_isolation(kind, package_obj, target_name, target_to_suite, command=None):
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
    if command:
        parsed = parse_cargo_test_command(command)
        if parsed["is_cargo_test"] and parsed["has_explicit_target_filter"]:
            targets = resolve_gate_targets(command, package_obj, target_to_suite)
            if targets:
                return _isolation_from_targets(targets)
    if target_name:
        src_path = None
        if package_obj is not None:
            tmeta = next(
                (t for t in package_obj.targets if t["name"] == target_name and "test" in t["kind"]),
                None,
            )
            if tmeta is not None:
                src_path = tmeta.get("src_path")
        info = classify_target_requirements(target_name, "test", src_path, target_to_suite)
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


def _compile_command_for_filtered_gates(gates):
    """Build a single `cargo test --no-run --message-format=json` command for target-filtered gates."""
    lib_packages = set()
    bins_packages = set()
    bin_targets = set()
    test_targets = set()
    covered = []

    for gate in gates:
        parsed = parse_cargo_test_command(gate.get("command", ""))
        if not parsed["is_cargo_test"]:
            continue
        pkg = parsed["package"] or gate.get("package")
        if not pkg:
            continue
        added_any = False
        if parsed["lib"]:
            lib_packages.add(pkg)
            added_any = True
        if parsed["bins"]:
            bins_packages.add(pkg)
            added_any = True
        for bname in parsed["bin_targets"]:
            bin_targets.add((pkg, bname))
            added_any = True
        for tname in parsed["test_targets"]:
            test_targets.add((pkg, tname))
            added_any = True
        if added_any:
            covered.append(gate["gate"])

    if not covered:
        return None, []

    args = ["cargo", "test", "--no-run", "--message-format=json"]
    pkgs_with_flags = sorted(
        lib_packages
        | bins_packages
        | {pkg for pkg, _ in bin_targets}
        | {pkg for pkg, _ in test_targets}
    )
    for pkg in pkgs_with_flags:
        args.extend(["-p", pkg])
    if lib_packages:
        args.append("--lib")
    if bins_packages:
        args.append("--bins")
    for _pkg, bname in sorted(bin_targets):
        args.extend(["--bin", bname])
    for _pkg, tname in sorted(test_targets):
        args.extend(["--test", tname])
    return " ".join(args), covered


def _build_compile_command_for_gates(gates):
    """Build a single cargo test --no-run command covering a homogeneous set of gates."""
    full_packages = set()
    full_gates = []
    filtered_gates = []

    for gate in gates:
        parsed = parse_cargo_test_command(gate.get("command", ""))
        if not parsed["is_cargo_test"]:
            continue
        pkg = parsed["package"] or gate.get("package")
        if not pkg:
            continue
        if parsed["has_explicit_target_filter"]:
            filtered_gates.append(gate)
        else:
            full_packages.add(pkg)
            full_gates.append(gate["gate"])

    if full_packages and not filtered_gates:
        args = ["cargo", "test", "--no-run", "--message-format=json"]
        for pkg in sorted(full_packages):
            args.extend(["-p", pkg])
        return " ".join(args), full_gates

    if filtered_gates and not full_packages:
        return _compile_command_for_filtered_gates(filtered_gates)

    if full_packages and filtered_gates:
        # Filtered gates whose package is already in full_packages are covered by full_packages;
        # otherwise fall back to compiling all referenced packages without narrowing flags so
        # Cargo still compiles full_packages integration targets.
        all_pkgs = set(full_packages)
        covered = list(full_gates)
        for gate in filtered_gates:
            parsed = parse_cargo_test_command(gate.get("command", ""))
            pkg = parsed["package"] or gate.get("package")
            if pkg:
                all_pkgs.add(pkg)
                covered.append(gate["gate"])
        args = ["cargo", "test", "--no-run", "--message-format=json"]
        for pkg in sorted(all_pkgs):
            args.extend(["-p", pkg])
        return " ".join(args), covered

    return None, []


def _build_compile_plan(gates):
    """Group cargo test gates sharing the default profile/features into compile-once steps."""
    full_packages = set()
    full_gates = []
    filtered_gates = []

    for gate in gates:
        parsed = parse_cargo_test_command(gate.get("command", ""))
        if not parsed["is_cargo_test"]:
            continue
        pkg = parsed["package"] or gate.get("package")
        if not pkg:
            continue
        if parsed["has_explicit_target_filter"]:
            # Pure --doc gates have no compiled test executable for --no-run.
            if (
                parsed["doc"]
                and not parsed["lib"]
                and not parsed["bins"]
                and not parsed["bin_targets"]
                and not parsed["test_targets"]
            ):
                gate["compile_group"] = None
                continue
            filtered_gates.append((pkg, gate))
        else:
            full_packages.add(pkg)
            full_gates.append(gate)

    if not full_gates and not filtered_gates:
        return []

    # Narrow gates whose package is already built in full share the default-profile build.
    covered_by_full = []
    standalone_filtered = []
    for pkg, gate in filtered_gates:
        if pkg in full_packages:
            covered_by_full.append(gate)
        else:
            standalone_filtered.append(gate)

    groups = []

    if full_gates:
        args = ["cargo", "test", "--no-run", "--message-format=json"]
        for pkg in sorted(full_packages):
            args.extend(["-p", pkg])
        default_gate_names = [g["gate"] for g in full_gates] + [g["gate"] for g in covered_by_full]
        for g in full_gates + covered_by_full:
            g["compile_group"] = "default-profile"
        groups.append(
            {
                "group": "default-profile",
                "features": "default",
                "profile": "test",
                "command": " ".join(args),
                "gates": default_gate_names,
            }
        )

    if standalone_filtered:
        cmd, covered = _compile_command_for_filtered_gates(standalone_filtered)
        if cmd and covered:
            group_name = "default-profile" if not groups else "target-filtered"
            for g in standalone_filtered:
                if g["gate"] in covered:
                    g["compile_group"] = group_name
            groups.append(
                {
                    "group": group_name,
                    "features": "default",
                    "profile": "test",
                    "command": cmd,
                    "gates": covered,
                }
            )

    return groups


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

    # El inventario se contrasta al planificar, no al ejecutar: un reparto
    # incompleto aborta el plan (selectivo incluido) antes de compilar ni
    # de crear gate o lane alguno. Sin pipeline.kts no hay asignacion que
    # contrastar (repos fixture: la clasificacion cae a la heuristica por
    # target, como hasta ahora).
    if os.path.isfile(os.path.join(root, "pipeline.kts")):
        _check_pipeline_suite_inventory(metadata, pipeline_suites)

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
    # A package that mixes pure targets with shared-resource targets is
    # split by default: the pure half runs without the external resources,
    # and the shared half declares what it needs. Keeping both in one gate
    # would make the pure half hostage to an endpoint it never uses, and
    # would compile the shared targets even when they cannot run.
    split_targets = not bool(getattr(args, "no_split_targets", False))

    def add_gate(gate, kind, package, command, reason, target_name=None, mandatory=True):
        pkg_obj = by_name.get(package) if package else None
        isolation = _gate_isolation(
            kind, pkg_obj, target_name, target_to_suite, command=command
        )
        gate_entry = {
            "gate": gate,
            "kind": kind,
            "package": package,
            "command": command,
            "reason": reason,
            "mandatory": bool(mandatory),
            "compile_group": "default-profile" if command.startswith("cargo test ") else None,
            **isolation,
        }
        gate_entry["requirements"] = compute_gate_requirements(
            gate_entry, pkg_obj, target_to_suite
        )
        gates.append(gate_entry)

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
            pkg_targets = resolve_gate_targets(
                f"cargo test -p {package_name}", package, target_to_suite
            )
            pure_objs = [t for t in pkg_targets if t["pure"]]
            non_pure_objs = [t for t in pkg_targets if not t["pure"]]
            if split_targets and pure_objs and non_pure_objs:
                add_gate(
                    f"test:{package_name}:pure",
                    "test",
                    package_name,
                    _build_target_command(package_name, pure_objs),
                    f"{test_reason}: targets puros del paquete sin dependencias externas",
                )
                add_gate(
                    f"test:{package_name}:it",
                    "test",
                    package_name,
                    _build_target_command(package_name, non_pure_objs),
                    f"{test_reason}: targets de integracion con recursos compartidos",
                )
            else:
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
    # The TypeScript types are generated from the served contract, so a
    # change to that contract alone must also select the type-check gate
    # (AUD16-10/HSP-503) -- without selecting the frontend test suite,
    # which does not read the contract.
    contract_inputs = frontend_type_check_contract_inputs(root)
    changed_contract_inputs = sorted(
        path for path in files if _strip_dot_slash(path) in contract_inputs
    )
    if changed_contract_inputs:
        add_gate(
            FRONTEND_TYPES_GATE,
            "frontend",
            None,
            "cd frontend && npm run type-check",
            "the served OpenAPI contract changed ("
            + ", ".join(changed_contract_inputs)
            + "): the generated TypeScript types must still match it",
        )
    if "frontend" in cause_names:
        add_gate(
            FRONTEND_GATE,
            "frontend",
            None,
            "cd frontend && npm test",
            "el frontend cambio: sus componentes tienen que seguir pasando",
        )
        add_gate(
            FRONTEND_TYPES_GATE,
            "frontend",
            None,
            "cd frontend && npm run type-check",
            "frontend changes must also pass the TypeScript compiler",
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
    # Explicit ownership avoids treating these known release inputs as unknown;
    # global inputs such as Cargo.toml still trigger their conservative causes.
    if "installer" in cause_names:
        add_gate(
            INSTALLER_GATE,
            "installer",
            None,
            "bash scripts/test-install.sh",
            "release installer and packaging inputs require the offline shell suite",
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

    # Build deduplicated target inventory with explicit per-target requirements.
    raw_targets = []
    for gate in gates:
        cmd = gate.get("command", "")
        parsed = parse_cargo_test_command(cmd)
        if not parsed["is_cargo_test"]:
            continue
        pkg_name = parsed["package"] or gate.get("package")
        pkg_obj = by_name.get(pkg_name) if pkg_name else None
        for info in resolve_gate_targets(cmd, pkg_obj, target_to_suite):
            raw_targets.append(
                {
                    "package": pkg_name,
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


# ───────────────── los recibos de ejecucion (HSP-398 F15) ─────────────────
#
# Un recibo acredita una garantia ya pagada: un gate que ejecuto y pasó con
# UNAS ENTRADAS CONCRETAS. Su identidad sigue el espiritu de FIX-04
# (que/quièn/con que entradas del manifiesto de conformidad de
# scripts/package-oci.sh): la identidad del recibo es SOLO el contenido de
# sus entradas relevantes -- el comando garantizado, las fuentes que cubre,
# y el artefacto compilado (el SHA de los binarios de test). La identidad del
# corredor (agente, sesion, tarea, run, host, fecha) queda grabada como
# procedencia y JAMAS entra en la identidad: una garantia acreditada no se
# re-ejecuta porque cambie quien pregunta, solo porque cambie lo que la
# garantia cubre.


def _hash_file(path):
    digest = hashlib.sha256()
    try:
        with open(path, "rb") as handle:
            for chunk in iter(lambda: handle.read(65536), b""):
                digest.update(chunk)
    except OSError:
        return None
    return digest.hexdigest()


def _iter_input_files(root, rel_path):
    """Yield repo-relative file paths for one input entry (file or directory)."""
    absolute = os.path.join(root, rel_path)
    if os.path.isfile(absolute):
        yield rel_path
        return
    if not os.path.isdir(absolute):
        return
    for dirpath, dirnames, filenames in os.walk(absolute):
        dirnames[:] = sorted(d for d in dirnames if d not in HASH_SKIP_DIRECTORIES)
        for name in sorted(filenames):
            full = os.path.join(dirpath, name)
            rel = os.path.relpath(full, root)
            if os.path.isfile(full):
                yield rel


def _hash_inputs(root, rel_paths):
    """SHA256 over the sorted (path, file-sha256) of every input file."""
    digest = hashlib.sha256()
    seen = set()
    files = []
    for rel in rel_paths:
        for found in _iter_input_files(root, rel):
            if found not in seen:
                seen.add(found)
                files.append(found)
    for rel in sorted(files):
        file_digest = _hash_file(os.path.join(root, rel))
        digest.update(rel.encode("utf-8"))
        digest.update(b"\0")
        digest.update((file_digest or "absent").encode("utf-8"))
        digest.update(b"\0")
    return digest.hexdigest()


def _toolchain_input_paths(root):
    """Present toolchain/lint configuration files: they shape every cargo gate."""
    return [
        name
        for name in sorted(GLOBAL_TOOLCHAIN_FILES)
        if os.path.exists(os.path.join(root, name))
    ]


def _package_code_inputs(package, root):
    """The code inputs of one workspace package (code dirs + manifest + build.rs)."""
    rels = []
    manifest_rel = os.path.relpath(package.manifest_path, root)
    rels.append(manifest_rel)
    build_rs = os.path.join(package.directory, "build.rs")
    if os.path.exists(build_rs):
        rels.append(os.path.relpath(build_rs, root))
    for directory in sorted(package.code_directories):
        rels.append(os.path.relpath(directory, root))
    return rels


def _dependency_closure(package_name, by_name):
    """The workspace-internal dependency closure of one package (itself included)."""
    seen = set()
    frontier = [package_name]
    while frontier:
        current = frontier.pop()
        if current in seen:
            continue
        seen.add(current)
        package = by_name.get(current)
        if package is not None:
            frontier.extend(sorted(package.depends_on))
    return sorted(seen)


def _load_artifact_manifest(path):
    """Parse the compiled-artifact manifest written by the executor.

    Rows are group, package, target, executable, sha256. Returns
    {group: {package: [(target, executable, sha256), ...]}}.
    """
    manifest = {}
    if not path or not os.path.exists(path):
        return manifest
    with open(path, encoding="utf-8") as handle:
        for line in handle:
            parts = line.rstrip("\n").split("\t")
            if len(parts) < 5:
                continue
            group, package, target, executable, sha = parts[:5]
            manifest.setdefault(group, {}).setdefault(package, []).append(
                (target, executable, sha)
            )
    return manifest


def _artifact_digest_for_gate(gate, manifest):
    """SHA256 over the compiled test artifacts of the gate's selected targets."""
    compile_group = gate.get("compile_group")
    package = gate.get("package")
    if not compile_group or not package:
        return "-"
    rows = manifest.get(compile_group, {}).get(package, [])
    if not rows:
        return "-"
    parsed = parse_cargo_test_command(gate.get("command", ""))
    if parsed["is_cargo_test"] and parsed["has_explicit_target_filter"]:
        wanted = set(parsed["test_targets"]) | set(parsed["bin_targets"])
        if parsed["lib"]:
            wanted.add(package)
            wanted.add(package.replace("-", "_"))
        if wanted:
            matched = [row for row in rows if row[0] in wanted]
            if matched:
                rows = matched
    digest = hashlib.sha256()
    for target, executable, sha in sorted(rows):
        digest.update(target.encode("utf-8"))
        digest.update(b"\0")
        digest.update(executable.encode("utf-8"))
        digest.update(b"\0")
        digest.update(sha.encode("utf-8"))
        digest.update(b"\0")
    return digest.hexdigest()


def _gate_input_paths(gate, root, by_name):
    """The per-gate relevant inputs: what changed invalidates its receipt.

    This mapping covers the gate's OWN inputs (its package code, toolchain,
    artifact, or the kind-specific paths). The planner's SELECTION causes —
    policy, config, frontend, scripts, unclassified, and the rest — are
    covered by the run-wide overlay (_selection_overlay_paths), which every
    receipt hash includes: those inputs select guarantees but may be read
    at runtime without ever moving the compiled artifact bytes.
    """
    kind = gate.get("kind")
    gate_name = gate.get("gate", "")
    package_name = gate.get("package")
    command = gate.get("command", "")
    is_cargo_test = command.startswith("cargo test")
    rels = []

    if is_cargo_test or kind in ("test", "ci_suites"):
        package = by_name.get(package_name)
        if package is not None:
            rels.extend(_package_code_inputs(package, root))
        rels.append("Cargo.lock")
        rels.extend(_toolchain_input_paths(root))
        if gate_name == CI_SUITES_GATE:
            rels.append("pipeline.kts")
        return rels
    if kind == "fmt":
        package = by_name.get(package_name)
        if package is not None:
            rels.extend(_package_code_inputs(package, root))
        rels.extend(_toolchain_input_paths(root))
        return rels
    if kind == "clippy":
        # Fail-closed conservatively: a dependency change can alter what the
        # lint engine sees (trait resolution, macro expansion), so a clippy
        # receipt binds to the code of its whole workspace dependency
        # closure. It may invalidate more than strictly needed, never less.
        for name in _dependency_closure(package_name, by_name):
            package = by_name.get(name)
            if package is not None:
                rels.extend(_package_code_inputs(package, root))
        rels.append("Cargo.lock")
        rels.extend(_toolchain_input_paths(root))
        return rels
    if gate_name == OPENAPI_GATE or kind == "openapi":
        rels.extend(["docs/openapi", "scripts/check-openapi.sh"])
        return rels
    if kind == "installer" or gate_name == INSTALLER_GATE:
        return sorted(INSTALLER_INPUTS)
    if kind == "scripts" or gate_name == SCRIPTS_GATE:
        scripts_dir = os.path.join(root, "scripts")
        if os.path.isdir(scripts_dir):
            rels.extend(
                os.path.join("scripts", name)
                for name in sorted(os.listdir(scripts_dir))
                if name.endswith(".py")
            )
        return rels
    if kind == "frontend" or gate_name in (FRONTEND_GATE, FRONTEND_TYPES_GATE):
        rels.append("frontend")
        if gate_name == FRONTEND_TYPES_GATE:
            # The type-check gate reads the served contract from outside
            # frontend/ (check:api-types): its receipt must answer for it.
            rels.extend(sorted(frontend_type_check_contract_inputs(root)))
        return rels
    if kind == "compose" or gate_name == COMPOSE_GATE:
        scripts_dir = os.path.join(root, "scripts")
        if os.path.isdir(scripts_dir):
            rels.extend(
                os.path.join("scripts", name)
                for name in sorted(os.listdir(scripts_dir))
                if name.startswith("compose-smoke")
            )
        deploy_dir = os.path.join(root, "deploy", "garage")
        if os.path.isdir(deploy_dir):
            rels.append(os.path.join("deploy", "garage"))
        rels.append("Containerfile")
        rels.append("compose.env.example")
        for name in sorted(os.listdir(root)):
            if name.startswith("compose") and name.endswith((".yaml", ".yml")):
                rels.append(name)
        return rels
    if kind == "helm" or gate_name == HELM_GATE:
        rels.extend(["charts", "scripts/test-helm-chart.sh", "scripts/garage-admin-double.py"])
        return rels
    # Unknown kind: fail closed on the package code, or on nothing safer.
    package = by_name.get(package_name)
    if package is not None:
        rels.extend(_package_code_inputs(package, root))
    return rels


def safe_receipt_name(gate_name):
    return gate_name.replace(":", "_").replace("/", "_")


def relevant_env_for_gate(gate):
    """The non-secret environment variables the gate's kind can answer to.

    Declared per kind and augmented with any target-scoped required_env from
    the gate's requirements, never collected from the whole environment.
    """
    kind = gate.get("kind") or ""
    base = list(RELEVANT_ENV_BY_KIND.get(kind, ()))
    reqs = gate.get("requirements") if isinstance(gate.get("requirements"), dict) else {}
    for var in reqs.get("required_env") or ():
        if var not in base:
            base.append(var)
    return tuple(base)


def compute_relevant_environment(gate):
    """Presence-and-value digest of the gate's relevant environment inputs.

    A variable the run does not set hashes as "<absent>" — its absence is
    itself an input, because the same gate skips itself (or behaves
    differently) exactly when the endpoint is missing. Secrets are excluded
    by construction: only the names above, never the whole environment.
    """
    digest = hashlib.sha256()
    for name in relevant_env_for_gate(gate):
        value = os.environ.get(name)
        rendered = value if value is not None else "<absent>"
        digest.update(name.encode("utf-8"))
        digest.update(b"=")
        digest.update(rendered.encode("utf-8"))
        digest.update(b"\0")
    return digest.hexdigest()


def compute_lane_binding(gate):
    """The execution lane the plan assigned, part of the receipt identity.

    The lane is HOW the guarantee ran (threads, isolation, shared
    resources): a receipt written for a serialized exclusive run does not
    cover a parallel re-run of the same command.
    """
    return {
        "isolation": gate.get("isolation"),
        "parallelizable": gate.get("parallelizable"),
        "shared_resources": sorted(gate.get("shared_resources") or []),
        "test_threads": gate.get("test_threads"),
    }


def compute_receipt_id(gate, root, by_name, manifest, overlay_paths=None):
    """The identity of the receipt: only WHAT the guarantee covers, never WHO.

    WHAT includes the planner's selection causes: every input whose change
    makes guarantees selected this run is an input of every receipt of the
    run (see _selection_overlay_paths) — a runtime-read policy or config
    never moves the artifact bytes, and only its content can invalidate.
    It also includes the relevant environment (endpoint, toolchain), the
    execution lane of the plan, and the toolchain files the gate binds to:
    an endpoint swap or a serialized-vs-parallel change must never be
    laundered by an old receipt.
    """
    inputs = _gate_input_paths(gate, root, by_name)
    overlay_paths = overlay_paths if overlay_paths is not None else []
    payload = {
        "schema": RECEIPT_SCHEMA,
        "gate": gate.get("gate"),
        "kind": gate.get("kind"),
        "command": gate.get("command"),
        "inputs": {
            "sources": _hash_inputs(root, inputs),
            "artifact": _artifact_digest_for_gate(gate, manifest),
            "selection_overlay": _hash_inputs(root, overlay_paths),
            "relevant_environment": compute_relevant_environment(gate),
            "lane": compute_lane_binding(gate),
        },
    }
    canonical = json.dumps(payload, sort_keys=True, separators=(",", ":"), ensure_ascii=False)
    return hashlib.sha256(canonical.encode("utf-8")).hexdigest()


def _metadata_cache_path(args):
    return getattr(args, "metadata_cache", "") or ""


def _load_metadata_cached(args, root):
    """cargo metadata once per run, shared by receipts and omission checks."""
    cache = _metadata_cache_path(args)
    if cache and os.path.exists(cache):
        with open(cache, encoding="utf-8") as handle:
            return json.load(handle)
    metadata = load_metadata(root)
    if cache:
        os.makedirs(os.path.dirname(cache), exist_ok=True)
        with open(cache, "w", encoding="utf-8") as handle:
            json.dump(metadata, handle)
    return metadata


def _receipt_log_matches(stored):
    """True when the receipt's copied log exists and still hashes to its SHA.

    A receipt whose log copy vanished or was tampered with cannot be shown
    to anyone: the credit it carries is unverifiable, so it must not be
    reused (fail closed, never silently accepted).
    """
    log_path = stored.get("log")
    log_sha = stored.get("log_sha256")
    if not log_path or not log_sha or log_path == "-":
        return False
    if not SHA256_HEX_RE.fullmatch(str(log_sha)):
        return False
    actual = _hash_file(str(log_path))
    return actual is not None and actual == log_sha


def cmd_receipts_check(args):
    """Decide, per gate, whether a stored receipt covers the current inputs.

    Output TSV: gate, decision (reuse|miss|unvalidated|unavailable),
    receipt_id, receipt_log, reason. `unvalidated` means the gate is a
    cargo test gate whose compile group did not produce an artifact
    manifest this run: freshness cannot be proven, so the receipt may not
    be credited (fail closed).
    """
    with open(args.plan, encoding="utf-8") as handle:
        plan = json.load(handle)
    root = os.path.abspath(args.root)
    manifest = _load_artifact_manifest(args.manifest)
    overlay_paths = _selection_overlay_paths(plan, root)
    by_name = {}
    metadata_ok = True
    try:
        metadata = _load_metadata_cached(args, root)
        by_name = build_packages(metadata)
        by_name = {package.name: package for package in by_name}
    except Exception:
        # Any metadata failure leaves the inputs uncomputable: fail soft
        # here (decisions "unavailable", the run re-executes) because the
        # receipt store is evidence, never a gate.
        metadata_ok = False

    store_dir = os.path.abspath(args.store_dir)
    rows = []
    for gate in plan["gates"]:
        gate_name = gate["gate"]
        decision = "miss"
        receipt_id = "-"
        receipt_log = "-"
        reason = ""
        receipt_path = os.path.join(store_dir, f"{safe_receipt_name(gate_name)}.receipt.json")
        stored = None
        if os.path.exists(receipt_path):
            try:
                with open(receipt_path, encoding="utf-8") as handle:
                    stored = json.load(handle)
            except (OSError, json.JSONDecodeError):
                stored = None
        if not metadata_ok:
            decision = "unavailable"
            reason = "sin metadatos del workspace no se pueden computar las entradas"
        else:
            receipt_id = compute_receipt_id(gate, root, by_name, manifest, overlay_paths)
            if stored is None:
                decision = "miss"
                reason = "no hay recibo previo"
            elif stored.get("receipt_id") != receipt_id:
                decision = "miss"
                reason = "las entradas cambiaron: el recibo previo no cubre este estado"
            elif stored.get("status") != "PASS":
                decision = "miss"
                reason = "el recibo previo no acredita PASS"
            elif not _receipt_log_matches(stored):
                # The log copy is the only readable evidence of the run the
                # receipt accredits: without it (vanished copy, unreadable
                # file, or a SHA that no longer matches) the credit is
                # unverifiable and the guarantee re-executes.
                decision = "unvalidated"
                receipt_id = str(stored.get("receipt_id") or receipt_id)
                reason = "la copia del log del recibo no existe o su sha no coincide"
            else:
                is_cargo_test = (gate.get("command") or "").startswith("cargo test")
                if is_cargo_test:
                    compiled_here = manifest.get(gate.get("compile_group") or "", {})
                    if package_gate_has_no_artifacts(gate, compiled_here):
                        # Fail closed, including gates with NO compile
                        # group at all: without a manifest of artifacts
                        # produced THIS run there is no provable artifact
                        # freshness, so the receipt is never credited.
                        decision = "unvalidated"
                        receipt_id = stored.get("receipt_id", receipt_id)
                        reason = (
                            "su grupo de compilacion no produjo manifiesto de artefactos "
                            "en esta corrida: no se puede probar la frescura del artefacto"
                        )
                    else:
                        decision = "reuse"
                        reason = "recibo valido: mismas entradas y mismo artefacto compilado"
                else:
                    decision = "reuse"
                    reason = "recibo valido: mismas entradas"
            if stored is not None:
                receipt_log = str(stored.get("log") or "-")
                if receipt_id == "-":
                    receipt_id = str(stored.get("receipt_id") or "-")
        rows.append("\t".join([gate_name, decision, receipt_id, receipt_log, reason]))

    os.makedirs(os.path.dirname(os.path.abspath(args.out)), exist_ok=True)
    with open(args.out, "w", encoding="utf-8") as handle:
        for row in rows:
            handle.write(row + "\n")
    for row in rows:
        print(row)


def package_gate_has_no_artifacts(gate, compiled_here):
    """True when the manifest holds no artifact rows for the gate's package."""
    package = gate.get("package")
    rows = compiled_here.get(package or "", [])
    return not rows


def _write_receipt_atomically(receipt, receipt_path):
    """Publish a receipt file atomically: temp file in the same directory,
    fsync, then rename over the destination. A crash mid-write can leave a
    stale or no receipt, never a HALF-WRITTEN one a later run would credit."""
    directory = os.path.dirname(receipt_path)
    os.makedirs(directory, exist_ok=True)
    handle = tempfile.NamedTemporaryFile(
        mode="w", encoding="utf-8", dir=directory, delete=False, suffix=".tmp"
    )
    try:
        with handle:
            json.dump(receipt, handle, indent=2, ensure_ascii=False)
            handle.write("\n")
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(handle.name, receipt_path)
    except BaseException:
        try:
            os.unlink(handle.name)
        except OSError:
            pass
        raise


def _write_bytes_atomically(destination, payload):
    """Write bytes atomically: temp file in the same directory, fsync, rename."""
    directory = os.path.dirname(destination)
    os.makedirs(directory, exist_ok=True)
    handle = tempfile.NamedTemporaryFile(
        mode="wb", dir=directory, delete=False, suffix=".tmp"
    )
    try:
        with handle:
            handle.write(payload)
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(handle.name, destination)
    except BaseException:
        try:
            os.unlink(handle.name)
        except OSError:
            pass
        raise


def cmd_receipts_record(args):
    """Record receipts for the guarantees this run executed and passed.

    A receipt is written ONLY for an executed PASS. A reused receipt gets
    its reuse provenance updated (who reused it, never a new identity). A
    FAIL over an identical receipt_id DELETES the receipt: identical inputs
    with a different outcome mean the guarantee is not stable, and a stale
    PASS must never launder that. A NOT_RUN row (cancelled, skipped, or a
    forced NOT_RUN for an undeclared omission) archives the previous receipt
    and revokes its active reference even when the inputs differ.
    """
    with open(args.plan, encoding="utf-8") as handle:
        plan = json.load(handle)
    root = os.path.abspath(args.root)
    manifest = _load_artifact_manifest(args.manifest)
    overlay_paths = _selection_overlay_paths(plan, root)
    decisions = {}
    if args.decisions and os.path.exists(args.decisions):
        with open(args.decisions, encoding="utf-8") as handle:
            for line in handle:
                parts = line.rstrip("\n").split("\t")
                if len(parts) >= 3:
                    decisions[parts[0]] = {"decision": parts[1], "receipt_id": parts[2]}

    metadata = _load_metadata_cached(args, root)
    by_name = {package.name: package for package in build_packages(metadata)}

    store_dir = os.path.abspath(args.store_dir)
    os.makedirs(store_dir, exist_ok=True)

    results = []
    if args.results and os.path.exists(args.results):
        with open(args.results, encoding="utf-8") as handle:
            for line in handle:
                line = line.rstrip("\n")
                if line:
                    results.append(line.split("\t"))

    gates_by_name = {gate["gate"]: gate for gate in plan["gates"]}
    recorded = 0
    reused = 0
    for row in results:
        if len(row) < 5:
            continue
        gate_name, status, _duration, _exit_code, note = row[:5]
        gate = gates_by_name.get(gate_name)
        if gate is None:
            continue
        receipt_path = os.path.join(store_dir, f"{safe_receipt_name(gate_name)}.receipt.json")
        if status == "PASS":
            # Fail closed, same rule as the check side: a cargo test gate
            # has a receipt ONLY with an artifact manifest of its compile
            # group produced this run. A cargo gate with NO compile group
            # has no artifact binding at all (legacy path), so it never
            # leaves a receipt either — a weakly-bound credit would
            # launder freshness.
            is_cargo_test = (gate.get("command") or "").startswith("cargo test")
            if is_cargo_test:
                compile_group = gate.get("compile_group") or ""
                rows = manifest.get(compile_group, {}).get(gate.get("package") or "", [])
                if not rows:
                    print(
                        f"recibo no registrado para {gate_name}: sin manifiesto de artefactos "
                        "de su grupo de compilacion en esta corrida",
                        file=sys.stderr,
                    )
                    continue
            receipt_id = compute_receipt_id(gate, root, by_name, manifest, overlay_paths)
            log_path = "-"
            for prefix in ("log: ", "log original: "):
                if prefix in note:
                    log_path = note.split(prefix, 1)[1].split(";", 1)[0].strip()
                    break
            # The log copy must exist AND match its recorded SHA, or the
            # receipt carries no readable evidence at all: a receipt whose
            # log is missing or corrupt accredits nothing, so it is never
            # written (a "-"-SHA receipt would be unverifiable forever).
            log_sha = "-"
            log_copy = os.path.join(store_dir, f"{safe_receipt_name(gate_name)}.receipt.log")
            if log_path != "-" and os.path.exists(log_path):
                log_sha = _hash_file(log_path)
                if log_sha is not None:
                    try:
                        with open(log_path, "rb") as src:
                            _write_bytes_atomically(log_copy, src.read())
                    except OSError:
                        # The copy could not be written: without a readable
                        # copy there is no evidence to point at, so the
                        # receipt records no log and stays uncredited.
                        log_sha = "-"
            if log_sha == "-":
                print(
                    f"recibo no registrado para {gate_name}: la copia verificable del log "
                    "no se pudo escribir (sin evidencia no hay acreditation)",
                    file=sys.stderr,
                )
                continue
            receipt = {
                "schema": RECEIPT_SCHEMA,
                "gate": gate_name,
                "kind": gate.get("kind"),
                "command": gate.get("command"),
                "receipt_id": receipt_id,
                "status": "PASS",
                "recorded_at": args.run_id,
                "commit": args.commit,
                "runner": {
                    # Provenance only: NEVER part of receipt_id.
                    "run_id": args.run_id,
                    "host": os.uname().nodename,
                },
                "inputs": {
                    "sources": None,  # recomputed on check; id is the binding
                    "relevant_environment": compute_relevant_environment(gate),
                    "lane": compute_lane_binding(gate),
                },
                "log": log_copy,
                "log_sha256": log_sha,
            }
            _write_receipt_atomically(receipt, receipt_path)
            recorded += 1
        elif status == "RECEIPT":
            decision = decisions.get(gate_name, {})
            stored = None
            if os.path.exists(receipt_path):
                try:
                    with open(receipt_path, encoding="utf-8") as handle:
                        stored = json.load(handle)
                except (OSError, json.JSONDecodeError):
                    stored = None
            if stored is not None:
                runner = stored.setdefault("reuse_provenance", [])
                runner.append({"run_id": args.run_id, "commit": args.commit})
                stored["reuses"] = int(stored.get("reuses") or 0) + 1
                _write_receipt_atomically(stored, receipt_path)
                reused += 1
        elif status in ("NOT_RUN", "BLOCKED"):
            # Preserve the old execution as history, but revoke its active
            # reference even if current inputs differ. Otherwise switching back
            # to those inputs can credit a PASS predating this NOT_RUN.
            if os.path.exists(receipt_path):
                with open(receipt_path, "rb") as source:
                    previous_bytes = source.read()
                history = os.path.join(store_dir, "history")
                name = safe_receipt_name(gate_name)
                digest = hashlib.sha256(previous_bytes).hexdigest()
                archived_path = os.path.join(history, f"{name}.{digest}.receipt.json")
                try:
                    previous = json.loads(previous_bytes)
                except (ValueError, UnicodeDecodeError):
                    previous = None
                if isinstance(previous, dict) and _receipt_log_matches(previous):
                    with open(previous["log"], "rb") as source:
                        log_bytes = source.read()
                    archived_log = os.path.join(history, f"{name}.{digest}.receipt.log")
                    _write_bytes_atomically(archived_log, log_bytes)
                    previous["original_log"] = previous["log"]
                    previous["log"] = archived_log
                    _write_receipt_atomically(previous, archived_path)
                else:
                    _write_bytes_atomically(archived_path, previous_bytes)
                os.remove(receipt_path)
                print(f"recibo archivado e invalidado por {status}: {gate_name}", file=sys.stderr)
        elif status == "FAIL":
            # Identical inputs must not keep a PASS receipt after a FAIL:
            # delete it so the next run re-executes instead of laundering
            # an unstable guarantee. The binding id comes from the check's
            # decisions; when those are missing (check failed or never
            # ran), the id is recomputed here — and if even that is
            # impossible, fail closed and invalidate anyway: an unprovable
            # receipt must never survive a FAIL.
            if os.path.exists(receipt_path):
                stored = None
                try:
                    with open(receipt_path, encoding="utf-8") as handle:
                        stored = json.load(handle)
                except (OSError, json.JSONDecodeError):
                    stored = None
                if stored is not None:
                    expected_id = decisions.get(gate_name, {}).get("receipt_id")
                    if not expected_id:
                        try:
                            expected_id = compute_receipt_id(
                                gate, root, by_name, manifest, overlay_paths
                            )
                        except Exception:
                            expected_id = None
                    if expected_id is None or stored.get("receipt_id") == expected_id:
                        try:
                            os.remove(receipt_path)
                        except OSError:
                            pass
                        print(
                            f"recibo invalidado por FAIL con entradas identicas: {gate_name}",
                            file=sys.stderr,
                        )

    print(f"recibos: {recorded} registrados, {reused} reutilizados (tienda: {store_dir})")


# Receipt protocol v4. Legacy mutable receipt files are NEVER read from the
# shared v4 store; only the source/artifact identity computation is shared.
# SQLite owns the active reference and fencing generation; published objects are
# exclusive, immutable-by-protocol files. No database lock spans gate execution.
# An unfinished operation remains active indefinitely, even across a reboot.
# This fences cooperative v4 writers, not legacy binaries or arbitrary host I/O.
def _v4_connect(store):
    os.makedirs(store, exist_ok=True)
    db = sqlite3.connect(os.path.join(store, "receipts.sqlite3"), timeout=10)
    db.execute("PRAGMA synchronous=FULL")
    db.executescript("""
        CREATE TABLE IF NOT EXISTS guarantees (
            gate TEXT PRIMARY KEY, generation INTEGER NOT NULL DEFAULT 0,
            owner TEXT, receipt TEXT);
        CREATE TABLE IF NOT EXISTS events (
            sequence INTEGER PRIMARY KEY, gate TEXT NOT NULL,
            generation INTEGER NOT NULL, operation TEXT NOT NULL,
            outcome TEXT NOT NULL, evidence TEXT NOT NULL);
    """)
    return db


def _v4_event(db, gate, generation, owner, outcome, evidence):
    db.execute("INSERT INTO events(gate,generation,operation,outcome,evidence) VALUES(?,?,?,?,?)",
               (gate, generation, owner, outcome, evidence))


def _v4_binding(args, gate, plan):
    """Return (SHA256 | None, reusable). Absence is never a truthy sentinel.

    Executed PASS can exist without a compiled-artifact manifest, but it may
    not become a reusable cargo receipt. Uncomputable inputs cannot accredit
    either a new execution or reuse. FAIL/NOT_RUN never need a binding to
    revoke this guarantee's previous active PASS.
    """
    try:
        root = os.path.abspath(args.root)
        metadata = _load_metadata_cached(args, root)
        by_name = {package.name: package for package in build_packages(metadata)}
        manifest = _load_artifact_manifest(args.manifest)
        binding = compute_receipt_id(gate, root, by_name, manifest,
                                     _selection_overlay_paths(plan, root))
        if not isinstance(binding, str) or not SHA256_HEX_RE.fullmatch(binding):
            return None, False
        is_cargo = (gate.get("command") or "").startswith("cargo test")
        reusable = not is_cargo or not package_gate_has_no_artifacts(
            gate, manifest.get(gate.get("compile_group") or "", {}))
        return binding, reusable
    except (Exception, SystemExit):
        return None, False


def _v4_snapshot(raw):
    try:
        value = json.loads(raw) if raw else None
        return value if isinstance(value, dict) else None
    except (ValueError, TypeError):
        return None


def _v4_wire_binding(raw):
    return raw if isinstance(raw, str) and SHA256_HEX_RE.fullmatch(raw) else None


def _v4_can_reuse(receipt, binding, reusable):
    return (binding is not None and reusable and receipt is not None
            and receipt.get("status") == "PASS" and receipt.get("receipt_id") == binding
            and _receipt_log_matches(receipt))


def cmd_receipts_v4_check(args):
    with open(args.plan, encoding="utf-8") as handle:
        plan = json.load(handle)
    rows = []
    store = os.path.abspath(args.store_dir)
    with contextlib.closing(_v4_connect(store)) as db:
        for gate in plan["gates"]:
            name = gate["gate"]
            token = uuid.uuid4().hex
            # Reserve BEFORE inspecting evidence. A crash at any subsequent
            # instruction leaves uncertainty, never a reusable stale PASS.
            with db:
                db.execute("BEGIN IMMEDIATE")
                db.execute("INSERT OR IGNORE INTO guarantees(gate) VALUES(?)", (name,))
                generation, owner, receipt = db.execute(
                    "SELECT generation,owner,receipt FROM guarantees WHERE gate=?", (name,)).fetchone()
                if owner is not None:
                    rows.append([name, "blocked", "-", "-", "v4: operacion activa o incierta", "-", str(generation)])
                    continue
                generation += 1
                db.execute("UPDATE guarantees SET generation=?,owner=? WHERE gate=?",
                           (generation, token, name))
                _v4_event(db, name, generation, token, "BEGIN", args.out)
            binding, reusable = _v4_binding(args, gate, plan)
            snapshot = _v4_snapshot(receipt)
            if binding is None:
                decision, reason = "unavailable", "v4: entradas no computables"
            elif snapshot is None or snapshot.get("receipt_id") != binding:
                decision, reason = "miss", "v4: sin recibo para estas entradas"
            elif not _v4_can_reuse(snapshot, binding, reusable):
                decision, reason = "unvalidated", "v4: falta artefacto o evidencia verificable"
            else:
                decision, reason = "reuse", "v4: mismas entradas y evidencia verificada"
            rows.append([name, decision, binding or "-", str(snapshot.get("log") or "-") if snapshot else "-",
                         reason, token, str(generation)])
    os.makedirs(os.path.dirname(os.path.abspath(args.out)), exist_ok=True)
    with open(args.out, "x", encoding="utf-8") as handle:
        for row in rows:
            handle.write("\t".join(row) + "\n")
    for row in rows:
        print("\t".join(row[:5]))


def _v4_object(store, payload):
    # Never overwrite, rename over, or unlink a publication. An interrupted
    # creation is an unreferenced object, not evidence a reader may discover.
    objects = os.path.join(store, "objects")
    os.makedirs(objects, exist_ok=True)
    path = os.path.join(objects, uuid.uuid4().hex + ".log")
    with open(path, "xb") as handle:
        handle.write(payload)
        handle.flush()
        os.fchmod(handle.fileno(), 0o400)
        os.fsync(handle.fileno())
    # Persist the directory entry before SQLite can commit a reference to it.
    fd = os.open(objects, os.O_RDONLY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)
    return path


def _v4_transition(status, expected, current, previous_valid, reusable, new_log):
    """The complete outcome matrix, independent of legacy sentinel semantics.

    Incompatible terminal results ALWAYS revoke the active PASS. Success
    requires a binding on BOTH sides; reuse additionally needs the previous
    immutable evidence, while executed success requires a NEW execution log.
    """
    bound = expected is not None and current is not None and expected == current
    if status in ("FAIL", "NOT_RUN", "BLOCKED"):
        return status, "revoke"
    if status == "RECEIPT" and bound and previous_valid:
        return "RECEIPT", "reuse"
    if status == "PASS" and bound and new_log:
        return "PASS", "publish" if reusable else "executed-only"
    return "NOT_RUN", "revoke"


def _v4_execution_log(row, store, previous):
    if "log: " not in row[4]:
        return None, None
    source = os.path.realpath(row[4].split("log: ", 1)[1].split(";", 1)[0].strip())
    # A previous publication is evidence for REUSE, not proof of a new
    # execution. Reject aliases/symlinks into the store and the prior source.
    if os.path.commonpath([source, os.path.realpath(store)]) == os.path.realpath(store):
        return None, None
    if previous and previous.get("source_log") == source:
        return None, None
    try:
        with open(source, "rb") as handle:
            return handle.read(), source
    except OSError:
        return None, None


def cmd_receipts_v4_record(args):
    with open(args.plan, encoding="utf-8") as handle:
        plan = json.load(handle)
    with open(args.results, encoding="utf-8") as handle:
        results = [line.rstrip("\n").split("\t") for line in handle if line.strip()]
    decisions = {}
    if args.decisions and os.path.exists(args.decisions):
        with open(args.decisions, encoding="utf-8") as handle:
            for line in handle:
                fields = line.rstrip("\n").split("\t")
                if len(fields) == 7:
                    decisions[fields[0]] = fields
    gates = {gate["gate"]: gate for gate in plan["gates"]}
    # Normalize at the public boundary ONCE, before any state transition.
    # Unknown, malformed or duplicate outcomes retain their durable owner:
    # treating them as terminal would silently reopen an uncertain guarantee.
    invalid = set()
    seen = set()
    allowed = {"PASS", "PASSED", "OK", "SUCCESS", "RECEIPT", "FAIL", "FAILED", "ERROR", "NOT_RUN", "BLOCKED"}
    for row in results:
        if not row or row[0] not in gates:
            continue
        name = row[0]
        if name in seen:
            invalid.add(name)
        seen.add(name)
        raw = row[1].strip().upper() if len(row) >= 2 else ""
        if len(row) < 5 or raw not in allowed:
            invalid.add(name)
        else:
            row[1] = "RECEIPT" if raw == "RECEIPT" else normalize_guarantee_status(raw)
    for row in results:
        if row and row[0] in invalid:
            row[1:] = ["NOT_RUN", "0", "77", "v4: estado desconocido, incompleto o duplicado; reserva incierta"]
    store = os.path.abspath(args.store_dir)
    with contextlib.closing(_v4_connect(store)) as db:
        for row in results:
            if len(row) < 5 or row[0] not in gates or row[0] in invalid:
                continue
            name, status = row[:2]
            decision = decisions.get(name)
            candidate = None
            valid = False
            owned = False
            if decision and decision[5] != "-":
                with db:
                    state = db.execute("SELECT generation,owner,receipt FROM guarantees WHERE gate=?", (name,)).fetchone()
                owned = state is not None and (str(state[0]), state[1]) == (decision[6], decision[5])
                if owned:
                    # Prepare outside the database transaction. Any crash or
                    # error leaves the durable owner; no timeout releases it.
                    gate = gates[name]
                    previous = _v4_snapshot(state[2])
                    expected = _v4_wire_binding(decision[2])
                    current, reusable = _v4_binding(args, gate, plan)
                    previous_valid = _v4_can_reuse(previous, current, reusable)
                    payload, source = _v4_execution_log(row, store, previous) if status == "PASS" else (None, None)
                    outcome, action = _v4_transition(status, expected, current, previous_valid,
                                                     reusable, payload is not None)
                    # HSP-466: the preflight cannot be bypassed by reuse,
                    # partial composition, or loss of GPG during execution.
                    if name == "scripts:installer" and shutil.which("gpg") is None and outcome in ("PASS", "RECEIPT"):
                        outcome, action = "NOT_RUN", "revoke"
                    publication = None
                    if action == "reuse":
                        candidate = dict(previous)
                        candidate.setdefault("reuse_provenance", []).append({"run_id": args.run_id, "commit": args.commit})
                        candidate["reuses"] = int(candidate.get("reuses") or 0) + 1
                    elif action in ("publish", "executed-only"):
                        publication = {
                            "schema": RECEIPT_SCHEMA, "gate": name, "kind": gate.get("kind"),
                            "command": gate.get("command"), "receipt_id": current,
                            "status": "PASS", "recorded_at": args.run_id, "commit": args.commit,
                            "runner": {"run_id": args.run_id, "host": os.uname().nodename},
                            "inputs": {"sources": None, "relevant_environment": compute_relevant_environment(gate),
                                       "lane": compute_lane_binding(gate)},
                            "log": _v4_object(store, payload),
                            "log_sha256": hashlib.sha256(payload).hexdigest(),
                            "source_log": source, "reusable": action == "publish",
                        }
                        candidate = publication if action == "publish" else None
                    # FAIL, NOT_RUN and rejected success revoke unconditionally:
                    # absent/recovered/changed bindings never preserve a prior
                    # PASS accidentally. Only the exact owner can do this.
                    with db:
                        db.execute("BEGIN IMMEDIATE")
                        changed = db.execute(
                            "UPDATE guarantees SET owner=NULL,receipt=? WHERE gate=? AND generation=? AND owner=?",
                            (json.dumps(candidate) if candidate else None, name, int(decision[6]), decision[5])).rowcount
                        if changed:
                            _v4_event(db, name, int(decision[6]), decision[5], outcome,
                                      json.dumps(candidate or publication) if candidate or publication else row[4])
                            valid = outcome in ("PASS", "RECEIPT")
                        else:
                            valid = False
            if status in ("PASS", "RECEIPT") and not valid:
                row[1:] = ["NOT_RUN", "0", "77", "v4: acreditacion bloqueada; operacion incierta, fencing o evidencia no verificable"]
    # This file belongs to this invocation. The final report consumes the
    # fenced outcomes, not the provisional PASS produced by a worker.
    _write_bytes_atomically(args.results, ("\n".join("\t".join(row) for row in results) + "\n").encode())


def cmd_receipts_v4_status(args):
    """Expose recovery generations without inferring any process liveness."""
    with contextlib.closing(_v4_connect(os.path.abspath(args.store_dir))) as db:
        rows = db.execute("SELECT gate,generation,owner,receipt FROM guarantees ORDER BY gate").fetchall()
        print(json.dumps([{
            "gate": gate, "generation": generation,
            "state": "UNCERTAIN_OR_ACTIVE" if owner is not None else "IDLE",
            "has_receipt": receipt is not None,
        } for gate, generation, owner, receipt in rows], indent=2))


def cmd_receipts_v4_recover(args):
    # This is an explicit operator attestation, NOT a liveness detector. No
    # PID, lease, age, or missing controller establishes cessation of writers.
    # Revocation only is always safe; reopening additionally requires evidence
    # that all writers have ceased. Never automatically assert resources clear.
    if not args.evidence_ref.strip():
        raise ValueError("recovery requires a nonempty evidence reference")
    with contextlib.closing(_v4_connect(os.path.abspath(args.store_dir))) as db:
        with db:
            db.execute("BEGIN IMMEDIATE")
            state = db.execute("SELECT generation,owner FROM guarantees WHERE gate=?", (args.gate,)).fetchone()
            if state is None or state[0] != args.generation:
                raise ValueError("stale or absent recovery generation")
            owner = None if args.writers_ceased else "QUARANTINED:" + uuid.uuid4().hex
            db.execute("UPDATE guarantees SET generation=generation+1,owner=?,receipt=NULL WHERE gate=?",
                       (owner, args.gate))
            _v4_event(db, args.gate, state[0] + 1, state[1] or "-",
                      "REOPEN_ATTESTED" if args.writers_ceased else "QUARANTINE", args.evidence_ref)


# ───────────── las omisiones declaradas (HSP-398 F14) ─────────────
#
# Los skips legitimos son solo los opcionales DECLARADOS. La declaracion no
# la inventa el corredor: la produce el propio toolchain de la garantia.
# Son declaraciones validas:
#   - un test de lib/integration que su BINARIO declara `ignored` en
#     `--list` (el atributo #[ignore] del codigo),
#   - un doctest cuya valla ```ignore esta en las fuentes del paquete: el
#     nombre del doctest en el log lleva "(line N)" y N es la linea exacta
#     de la valla.
# Toda otra omission (marcadores NOT_RUN:/SKIP:, tests ignorados que el
# binario no declara, corridas vacias) es una garantia obligatoria sin
# resultado ejecutado: NOT_RUN, nunca PASS.

RESULT_LINE_RE = re.compile(
    r"^test result:\s*(?:ok|FAILED)\.\s*(\d+)\s*passed;\s*(\d+)\s*failed;\s*(\d+)\s*ignored;"
)
# Modern cargo appends the #[ignore] reason inline: "test name ... ignored, <reason>".
IGNORED_TEST_RE = re.compile(r"^\s*test\s+(.*?)\s*\.\.\.\s*ignored(?:,|\s|$)")
DOCTEST_NAME_RE = re.compile(r"^(.*?\.(?:rs|md))\s+-\s+.*\(line (\d+)\)$")
SKIP_MARKER_RE = re.compile(r"^\s*(NOT_RUN:|SKIPPED(:|\s|$)|SKIP:)")


def parse_test_log(path):
    """Counts and omission names from a cargo test log."""
    passed = failed = ignored = markers = 0
    ignored_names = []
    marker_lines = []
    try:
        with open(path, encoding="utf-8", errors="replace") as handle:
            for line in handle:
                line = line.rstrip("\n")
                result = RESULT_LINE_RE.match(line)
                if result:
                    passed += int(result.group(1))
                    failed += int(result.group(2))
                    ignored += int(result.group(3))
                    continue
                ignored_test = IGNORED_TEST_RE.match(line)
                if ignored_test:
                    ignored_names.append(ignored_test.group(1))
                    continue
                if SKIP_MARKER_RE.match(line):
                    markers += 1
                    marker_lines.append(line.strip())
    except OSError:
        return None
    return {
        "passed": passed,
        "failed": failed,
        "ignored": ignored,
        "markers": markers,
        "ignored_names": ignored_names,
        "marker_lines": marker_lines,
    }


def declared_doctest_ignores(root, package):
    """(relpath, line) of every ```ignore fence in the package's doc comments.

    cargo names doctests relative to the PACKAGE ("src/lib.rs - x
    (line N)"), so the declaration key uses the package-relative path; the
    repo-relative form is accepted too (a root package or another cargo
    version may name them from the repo root — both forms name the SAME
    fence, so accepting both can only declare a fence that really exists).
    """
    declared = set()
    if package is None:
        return declared
    directories = set(package.code_directories)
    directories.add(os.path.join(package.directory, "tests"))
    for directory in sorted(directories):
        if not os.path.isdir(directory):
            continue
        for dirpath, dirnames, filenames in os.walk(directory):
            dirnames[:] = [d for d in dirnames if d not in HASH_SKIP_DIRECTORIES]
            for name in sorted(filenames):
                if not name.endswith(".rs"):
                    continue
                full = os.path.join(dirpath, name)
                rels = {
                    os.path.relpath(full, package.directory),
                    os.path.relpath(full, root),
                }
                try:
                    with open(full, encoding="utf-8", errors="replace") as handle:
                        for lineno, line in enumerate(handle, start=1):
                            stripped = line.strip()
                            doc = None
                            if stripped.startswith("///"):
                                doc = stripped[3:]
                            elif stripped.startswith("//!"):
                                doc = stripped[3:]
                            if doc is None:
                                continue
                            doc = doc.strip()
                            if not doc.startswith("```"):
                                continue
                            attrs = [a.strip() for a in doc[3:].split(",")]
                            if "ignore" in attrs:
                                for rel in rels:
                                    declared.add((rel, lineno))
                except OSError:
                    continue
    return declared


def _list_entries(executable, extra_args, problems):
    """(name, is_ignored) pairs one binary lists; None when it cannot list."""
    try:
        completed = subprocess.run(
            [executable, *extra_args, "--list"],
            capture_output=True,
            text=True,
            timeout=60,
        )
    except (OSError, subprocess.SubprocessError) as error:
        problems.append(f"{os.path.basename(executable)}: {error}")
        return None
    if completed.returncode != 0:
        problems.append(
            f"{os.path.basename(executable)}: --list salio con {completed.returncode}"
        )
        return None
    entries = []
    for line in completed.stdout.splitlines():
        line = line.rstrip()
        if line.endswith(": ignored"):
            entries.append((line[: -len(": ignored")].strip(), True))
        elif line.endswith(": test"):
            entries.append((line[: -len(": test")].strip(), False))
    return entries


def declared_lib_ignores(manifest, gate):
    """Names each compiled test binary of the gate's package declares ignored.

    The declaration is produced by the binary itself: `--ignored --list`
    lists ONLY the tests whose #[ignore] attribute excludes them from the
    default selection. Older toolchains mark them ': ignored' in the plain
    --list instead; both declaration routes are accepted, and nothing else
    is.
    """
    compile_group = gate.get("compile_group")
    package = gate.get("package")
    if not compile_group or not package:
        return None, ["sin grupo de compilacion no hay binarios que declaren omisiones"]
    rows = manifest.get(compile_group, {}).get(package, [])
    if not rows:
        return None, ["sin manifiesto de artefactos no hay binarios que declaren omisiones"]
    declared = set()
    problems = []
    for _target, executable, _sha in sorted(rows):
        plain = _list_entries(executable, [], problems)
        if plain is None:
            continue
        # Older toolchains mark the ignored ones in the plain listing.
        declared |= {name for name, is_ignored in plain if is_ignored}
        # Current toolchains list EVERY test ': test' even under --ignored:
        # there the LISTING ITSELF is the declaration (it holds only the
        # tests the #[ignore] attribute excludes), whatever the suffix.
        ignored_only = _list_entries(executable, ["--ignored"], problems)
        if ignored_only is None:
            continue
        declared |= {name for name, _flag in ignored_only}
    return declared, problems


def cmd_check_omissions(args):
    """Verdict: are every omission in this log declared optional?

    Exit codes: 0 every omission is declared (or there are none and tests
    executed); 1 at least one omission is undeclared; 2 the declaration
    could not be produced (fail closed: the caller must NOT accredited a
    PASS it cannot justify).
    """
    with open(args.plan, encoding="utf-8") as handle:
        plan = json.load(handle)
    root = os.path.abspath(args.root)
    gate = next((g for g in plan["gates"] if g["gate"] == args.gate), None)
    if gate is None:
        print(f"VERDICT\tundeclared")
        print(f"UNDECLARED\tgate {args.gate} no esta en el plan")
        return 1
    parsed = parse_test_log(args.log)
    if parsed is None:
        print("VERDICT\tundeclared")
        print("UNDECLARED\tel log no se puede leer")
        return 2
    omissions = parsed["ignored"] + parsed["markers"]
    if omissions == 0:
        print("VERDICT\tdeclared")
        print("DECLARED\t0")
        return 0

    metadata = _load_metadata_cached(args, root)
    by_name = {package.name: package for package in build_packages(metadata)}
    manifest = _load_artifact_manifest(args.manifest)
    declared_lib, problems = declared_lib_ignores(manifest, gate)
    doctest_ignores = declared_doctest_ignores(root, by_name.get(gate.get("package")))

    undeclared = []
    declared_count = 0
    for name in parsed["ignored_names"]:
        doctest = DOCTEST_NAME_RE.match(name)
        if doctest and (doctest.group(1), int(doctest.group(2))) in doctest_ignores:
            declared_count += 1
            continue
        if declared_lib is not None and any(
            # Exact match, or a libtest-truncated prefix that ends on a
            # MODULE boundary: "foo" must not be declared by "foobar",
            # only by "foo::bar" (the truncation of "foo::bar_baz").
            name == d or d.startswith(name + "::")
            for d in declared_lib
        ):
            declared_count += 1
            continue
        undeclared.append(name)
    # Fail closed on the mismatch class: the summary line counts more
    # omissions than the log names individually. An omission this parser
    # could not NAME cannot be matched against any declaration, so it is
    # undeclared, never silently declared.
    unnamed = parsed["ignored"] - len(parsed["ignored_names"])
    for _ in range(max(0, unnamed)):
        undeclared.append("<omision sin nombre en el log>")
    # A runtime skip marker is a self-declared omission of the guarantee's
    # own execution; the declared-skips machinery only accepts declarations
    # produced by the toolchain (#[ignore] attributes / doctest fences), so
    # markers stay undeclared and fail closed.
    for line in parsed["marker_lines"]:
        undeclared.append(line)

    if problems and declared_lib is None:
        # The declaration could not be produced at all: fail closed.
        print("VERDICT\tundeclared")
        print("UNDECLARED\t" + "; ".join(problems))
        return 2
    if undeclared:
        print("VERDICT\tundeclared")
        print("UNDECLARED\t" + ", ".join(undeclared))
        return 1
    print("VERDICT\tdeclared")
    print(f"DECLARED\t{declared_count}")
    return 0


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


def _clean_sep_field(value, fallback="-"):
    sep = "\x1f"
    if value is None or value == "":
        return fallback
    return str(value).replace("\r", " ").replace("\n", " ").replace(sep, " ")


def _load_target_context(args, root):
    """Load pipeline suite map and workspace packages when needed for preflight."""
    target_to_suite = {}
    for suite_name, targets in parse_pipeline_suites(root).items():
        for target_name in targets:
            target_to_suite[target_name] = suite_name
    by_name = {}
    try:
        metadata = _load_metadata_cached(args, root)
        by_name = {pkg.name: pkg for pkg in build_packages(metadata)}
    except (SystemExit, Exception):
        by_name = {}
    return by_name, target_to_suite


def cmd_preflight(args):
    """Evaluate target-scoped precondition for a single gate and command."""
    root = os.path.abspath(args.root)
    gate = {"gate": args.gate, "kind": "test", "command": args.command or ""}
    if args.plan and os.path.isfile(args.plan):
        try:
            with open(args.plan, encoding="utf-8") as handle:
                plan = json.load(handle)
            found = next((g for g in plan.get("gates", []) if g.get("gate") == args.gate), None)
            if found is not None:
                gate = found
        except (OSError, json.JSONDecodeError):
            pass

    effective_command = args.command if args.command else gate.get("command", "")
    needs_context = not (
        effective_command == gate.get("command", "")
        and isinstance(gate.get("requirements"), dict)
        and "required_env" in gate["requirements"]
    )
    by_name = {}
    target_to_suite = {}
    if needs_context and parse_cargo_test_command(effective_command)["is_cargo_test"]:
        by_name, target_to_suite = _load_target_context(args, root)

    status, note = evaluate_gate_precondition(
        gate,
        by_name=by_name,
        target_to_suite=target_to_suite,
        command_override=effective_command,
    )
    print(f"STATUS\t{status}")
    print(f"NOTE\t{note}")
    return 0


def cmd_preflight_plan(args):
    """Evaluate preconditions for all plan gates before compilation and filter compile_plan."""
    with open(args.plan, encoding="utf-8") as handle:
        plan = json.load(handle)
    root = os.path.abspath(args.root)
    gates = plan.get("gates") or []
    gates_by_name = {g["gate"]: g for g in gates}

    needs_context = any(
        parse_cargo_test_command(g.get("command", ""))["is_cargo_test"]
        and not (
            isinstance(g.get("requirements"), dict)
            and "required_env" in g["requirements"]
        )
        for g in gates
    )
    by_name = {}
    target_to_suite = {}
    if needs_context:
        by_name, target_to_suite = _load_target_context(args, root)

    sep = "\x1f"
    preflight_status = {}
    preflight_rows = []
    for gate in gates:
        status, note = evaluate_gate_precondition(
            gate,
            by_name=by_name,
            target_to_suite=target_to_suite,
        )
        preflight_status[gate["gate"]] = status
        preflight_rows.append(
            sep.join(
                [
                    _clean_sep_field(gate["gate"]),
                    _clean_sep_field(status, "OK"),
                    _clean_sep_field(note, ""),
                    _clean_sep_field(gate.get("command"), ""),
                ]
            )
        )

    os.makedirs(os.path.dirname(os.path.abspath(args.out)), exist_ok=True)
    with open(args.out, "w", encoding="utf-8") as handle:
        for row in preflight_rows:
            handle.write(row + "\n")

    if args.compile_out:
        selected = {
            item.strip() for item in (args.only_gates or "").split(",") if item.strip()
        }
        compile_rows = []
        for idx, group in enumerate(plan.get("compile_plan") or [], start=1):
            group_name = _clean_sep_field(group.get("group"), f"group-{idx}")
            orig_cmd = _clean_sep_field(group.get("command"), "")
            if not orig_cmd:
                continue
            group_gates = [
                gates_by_name[name]
                for name in (group.get("gates") or [])
                if name in gates_by_name
            ]
            active_gates = [
                g for g in group_gates if not selected or g["gate"] in selected
            ]
            runnable = [
                g for g in active_gates if preflight_status.get(g["gate"], "OK") == "OK"
            ]
            blocked = [
                g for g in active_gates if preflight_status.get(g["gate"], "OK") != "OK"
            ]

            action = "RUN"
            cmd = orig_cmd
            if active_gates and not runnable:
                action = "SKIP_PREFLIGHT"
            elif blocked and runnable:
                rebuilt, _covered = _build_compile_command_for_gates(runnable)
                if rebuilt:
                    cmd = _clean_sep_field(rebuilt, orig_cmd)
                else:
                    action = "SKIP_PREFLIGHT"
            compile_rows.append(sep.join([f"{idx:04d}", group_name, cmd, action]))

        os.makedirs(os.path.dirname(os.path.abspath(args.compile_out)), exist_ok=True)
        with open(args.compile_out, "w", encoding="utf-8") as handle:
            for row in compile_rows:
                handle.write(row + "\n")

    return 0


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
        accreditation = "executed"
        if status == "RECEIPT":
            status = "PASS"
            accreditation = "receipt"
        elif status != "PASS":
            accreditation = "none"
        if not entry.get("mandatory", True) and status == "NOT_RUN":
            entry["skip_legitimate"] = True
        entry["accreditation"] = accreditation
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

    verdict = evaluate_delivery_verdict(
        [
            {
                "name": gate["gate"],
                "status": gate["status"],
                "mandatory": gate.get("mandatory", True),
            }
            for gate in gates
        ],
        extra_failed=any(cp.get("status") == "FAIL" for cp in compile_plan_entries),
        mode=args.mode,
        strict_delivery=True,
    )
    result = verdict["result"]

    raw_jobs = getattr(args, "effective_jobs", "UNKNOWN")
    try:
        effective_jobs: object = int(str(raw_jobs))
        if effective_jobs <= 0:
            effective_jobs = "UNKNOWN"
    except (TypeError, ValueError):
        effective_jobs = "UNKNOWN"

    report = {
        "schema": SCHEMA,
        "mode": args.mode,
        "execution_mode": plan.get("execution_mode", "selective"),
        "escalation_reasons": plan.get("escalation_reasons", []),
        "result": result,
        "delivery_verdict": verdict,
        "duration_ms": total_duration,
        "limits": args.limits,
        # Comparability factors the caller actually knows (HSP-591):
        # effective parallelism resolved by the shell lane, plus the
        # operator-declared cache temperature / configuration. UNKNOWN
        # is honest when the environment does not declare them.
        "effective_jobs": effective_jobs,
        "cache_temperature": getattr(args, "cache_temperature", "unknown"),
        "configuration": getattr(args, "configuration", "UNKNOWN"),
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
        return 0
    if result == "PASS":
        return 0
    if result == "FAIL":
        print("  hay gates que han fallado: lo afectado NO esta en verde", file=sys.stderr)
        return verdict["exit_code"]
    if result == "BLOCKED":
        print("  hay gates bloqueados por el entorno: lo afectado NO esta acreditado", file=sys.stderr)
        return verdict["exit_code"]
    if not gates:
        print("  no habia gates que correr: no se ha ejecutado ninguna prueba", file=sys.stderr)
        return verdict["exit_code"]
    print("  hay gates que NO se han ejecutado: un NOT_RUN no es un PASS", file=sys.stderr)
    return verdict["exit_code"]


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
    plan.add_argument(
        "--no-split-targets",
        action="store_true",
        help="keep a mixed package in one gate instead of separating its pure and shared targets",
    )
    plan.add_argument("--mode", choices=("selective", "full"), default="selective")
    plan.add_argument("--out", required=True)
    plan.add_argument("--tsv", required=True)
    plan.set_defaults(handler=cmd_plan)

    explain = subparsers.add_parser("explain", help="imprime el plan")
    explain.add_argument("--plan", required=True)
    explain.set_defaults(handler=cmd_explain)

    preflight = subparsers.add_parser(
        "preflight",
        help="evaluate target-scoped precondition for a single gate",
    )
    preflight.add_argument("--plan", default="")
    preflight.add_argument("--root", required=True)
    preflight.add_argument("--gate", required=True)
    preflight.add_argument("--command", default="")
    preflight.add_argument("--metadata-cache", default="")
    preflight.set_defaults(handler=cmd_preflight)

    preflight_plan = subparsers.add_parser(
        "preflight-plan",
        help="evaluate target-scoped preconditions for all plan gates before compilation",
    )
    preflight_plan.add_argument("--plan", required=True)
    preflight_plan.add_argument("--root", required=True)
    preflight_plan.add_argument("--metadata-cache", default="")
    preflight_plan.add_argument("--only-gates", default="")
    preflight_plan.add_argument("--out", required=True)
    preflight_plan.add_argument("--compile-out", default="")
    preflight_plan.set_defaults(handler=cmd_preflight_plan)

    report = subparsers.add_parser("report", help="escribe el informe JSON")
    report.add_argument("--plan", required=True)
    report.add_argument("--results", default="")
    report.add_argument("--phases", default="")
    report.add_argument("--wall-duration-ms", type=int, default=None)
    report.add_argument("--out", required=True)
    report.add_argument("--mode", default="run")
    report.add_argument("--limits", default="none")
    report.add_argument("--effective-jobs", default="UNKNOWN")
    report.add_argument("--cache-temperature", default="unknown", choices=("cold", "warm", "unknown", "UNKNOWN"))
    report.add_argument("--configuration", default="UNKNOWN")
    report.set_defaults(handler=cmd_report)

    receipts_check = subparsers.add_parser(
        "receipts-check",
        help="decide por gate si un recibo cubre las entradas actuales",
    )
    receipts_check.add_argument("--plan", required=True)
    receipts_check.add_argument("--root", required=True)
    receipts_check.add_argument("--manifest", default="")
    receipts_check.add_argument("--store-dir", required=True)
    receipts_check.add_argument("--metadata-cache", default="")
    receipts_check.add_argument("--out", required=True)
    receipts_check.set_defaults(handler=cmd_receipts_check)

    receipts_record = subparsers.add_parser(
        "receipts-record",
        help="registra recibos de los PASS ejecutados y anota las reutilizaciones",
    )
    receipts_record.add_argument("--plan", required=True)
    receipts_record.add_argument("--root", required=True)
    receipts_record.add_argument("--results", required=True)
    receipts_record.add_argument("--decisions", default="")
    receipts_record.add_argument("--manifest", default="")
    receipts_record.add_argument("--store-dir", required=True)
    receipts_record.add_argument("--metadata-cache", default="")
    receipts_record.add_argument("--run-id", default="")
    receipts_record.add_argument("--commit", default="")
    receipts_record.set_defaults(handler=cmd_receipts_record)

    for verb, handler in (("receipts-v4-check", cmd_receipts_v4_check),
                          ("receipts-v4-record", cmd_receipts_v4_record)):
        command = subparsers.add_parser(verb, help="receipts v4: durable per-guarantee fencing")
        command.add_argument("--plan", required=True)
        command.add_argument("--root", required=True)
        command.add_argument("--manifest", default="")
        command.add_argument("--store-dir", required=True)
        command.add_argument("--metadata-cache", default="")
        if verb.endswith("check"):
            command.add_argument("--out", required=True)
        else:
            command.add_argument("--results", required=True)
            command.add_argument("--decisions", required=True)
            command.add_argument("--run-id", default="")
            command.add_argument("--commit", default="")
        command.set_defaults(handler=handler)
    status = subparsers.add_parser("receipts-v4-status", help="list durable generations for explicit recovery; no PID inference")
    status.add_argument("--store-dir", required=True)
    status.set_defaults(handler=cmd_receipts_v4_status)
    recover = subparsers.add_parser("receipts-v4-recover", help="explicit quarantine or attested reopening; never automatic")
    recover.add_argument("--store-dir", required=True)
    recover.add_argument("--gate", required=True)
    recover.add_argument("--generation", required=True, type=int)
    recover.add_argument("--evidence-ref", required=True)
    recover.add_argument("--writers-ceased", action="store_true",
                         help="operator attests ALL writers ceased; a missing PID is NOT evidence")
    recover.set_defaults(handler=cmd_receipts_v4_recover)

    check_pipeline_suites = subparsers.add_parser(
        "check-pipeline-suites",
        help="verifica que cada target test del workspace aparece exactamente una vez en pipeline.kts",
    )
    check_pipeline_suites.add_argument("--root", required=True)
    check_pipeline_suites.set_defaults(handler=cmd_check_pipeline_suites)

    check_omissions = subparsers.add_parser(
        "check-omissions",
        help="verifica que toda omission del log esta declarada opcional",
    )
    check_omissions.add_argument("--plan", required=True)
    check_omissions.add_argument("--root", required=True)
    check_omissions.add_argument("--gate", required=True)
    check_omissions.add_argument("--log", required=True)
    check_omissions.add_argument("--manifest", default="")
    check_omissions.add_argument("--metadata-cache", default="")
    check_omissions.set_defaults(handler=cmd_check_omissions)

    args = parser.parse_args()
    code = args.handler(args)
    sys.exit(code or 0)


if __name__ == "__main__":
    main()
