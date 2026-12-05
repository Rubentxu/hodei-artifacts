#!/usr/bin/env node
// A consumer of the MCP descriptor registry, and it is a consumer and not
// a test of the registry: it speaks the contract of the MCP Registry v0.1
// **over HTTP**, resolves the descriptor of a server and installs the
// package it points at with the **real npm client**.
//
// What it does not do is use the code of the repository: it does not link
// the Rust crates of Hodei, it does not read the catalog and it does not
// know how the registry stores anything. It talks to the service the way a
// third party would, and the only thing it trusts is what the service
// answers and what the bytes it downloads hash to.
//
// What it proves, and only this:
//!
//! 1. a client written for the contract discovers a server in the
//!    subregistry (the listing and the detail of the contract);
//! 2. the descriptor it reads names a package with a version and a
//!    SHA-256;
//! 3. the bytes the service serves for that package hash to that
//    SHA-256, which is what the descriptor declares;
//! 4. the real client (`npm install`) installs those very bytes.
//
// How it runs:
//
//   HODEI_BASE_URL=http://127.0.0.1:3000 \
//   HODEI_TOKEN=<bearer> \
//   HODEI_SERVER=acme/weather \
//   node tests/consumer/mcp-registry-consumer.mjs
//
// The answer is a JSON report on the standard output and the trace of the
// steps on the standard error. The exit code is 0 when the verdict is
// PASS and 1 when it is not.

import { createHash } from "node:crypto";
import { execFileSync } from "node:child_process";
import { mkdtempSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

/// The base address of the service.
const base = (process.env.HODEI_BASE_URL ?? "http://127.0.0.1:3000").replace(/\/+$/, "");

/// The credential of the consumer.
const token = process.env.HODEI_TOKEN ?? "";

/// The server the consumer looks for. Without it, the first one of the
/// listing is taken.
const wanted = process.env.HODEI_SERVER ?? "";

/// The npm client of the consumer.
const npm = process.env.HODEI_NPM ?? "npm";

/// The directory where the consumer installs. Without it, a temporary one.
const workdir = process.env.HODEI_WORKDIR ?? mkdtempSync(join(tmpdir(), "mcp-consumer-"));

/// The key of the metadata of the registry in the answer of the contract.
const META = "io.modelcontextprotocol.registry/official";

function trace(message) {
  process.stderr.write(`[consumer] ${message}\n`);
}

function fail(message) {
  const report = { verdict: "FAIL", reason: message };
  process.stdout.write(`${JSON.stringify(report, null, 2)}\n`);
  trace(`FAIL: ${message}`);
  process.exit(1);
}

/// A GET of the service, with the credential of the consumer.
async function get(path) {
  const response = await fetch(`${base}${path}`, {
    headers: { authorization: `Bearer ${token}` },
  });
  if (!response.ok) {
    fail(`GET ${path} answered ${response.status}`);
  }
  return await response.json();
}

/// The name of the tarball of a package of npm.
///
/// The scope is not part of the name of the file: `@acme/widget` is
/// `widget-1.0.0.tgz`.
function the_tarball_name(identifier, version) {
  const bare = identifier.startsWith("@") ? identifier.slice(identifier.indexOf("/") + 1) : identifier;
  return `${bare}-${version}.tgz`;
}

/// The address of the tarball of a package of npm.
function the_tarball_url(pkg) {
  const baseOfRegistry = pkg.registryBaseUrl.replace(/\/+$/, "");
  return `${baseOfRegistry}/${pkg.identifier}/-/${the_tarball_name(pkg.identifier, pkg.version)}`;
}

/// The SHA-256 of some bytes, in hexadecimal.
function sha256(bytes) {
  return createHash("sha256").update(bytes).digest("hex");
}

/// The directory where the package is installed.
function the_installed_path(identifier) {
  return join(workdir, "node_modules", ...identifier.split("/"));
}

async function main() {
  trace(`the service is at ${base}`);
  trace(`the work directory is ${workdir}`);

  // 1. The discovery: the listing of the contract.
  const listing = await get("/v0.1/servers?limit=100");
  const servers = listing.servers ?? [];
  trace(`the listing answers ${listing.metadata?.count ?? servers.length} servers`);
  if (servers.length === 0) {
    fail("the subregistry lists no server");
  }
  const found = wanted
    ? servers.find((entry) => entry.server?.name === wanted)
    : servers[0];
  if (!found) {
    fail(`the subregistry does not list the server ${wanted}`);
  }
  const name = found.server.name;
  trace(`the server is ${name}`);

  // 2. The detail of the contract: the descriptor of its latest version.
  const detail = await get(
    `/v0.1/servers/${encodeURIComponent(name)}/versions/${encodeURIComponent(found.server.version)}`,
  );
  const descriptor = detail.server;
  trace(`the descriptor of ${name}@${descriptor.version} carries ${descriptor.packages?.length ?? 0} packages`);
  const packages = (descriptor.packages ?? []).filter((pkg) => pkg.registryType === "npm");
  if (packages.length === 0) {
    fail(`the descriptor of ${name} points at no package of npm`);
  }
  const pkg = packages[0];
  trace(`the package is ${pkg.identifier}@${pkg.version}`);

  // 3. The bytes: the digest the descriptor declares has to be the digest
  //    of what the service serves.
  const tarballUrl = the_tarball_url(pkg);
  trace(`the tarball is at ${tarballUrl}`);
  const response = await fetch(tarballUrl, {
    headers: { authorization: `Bearer ${token}` },
  });
  if (!response.ok) {
    fail(`the tarball answered ${response.status}`);
  }
  const bytes = Buffer.from(await response.arrayBuffer());
  const downloaded = sha256(bytes);
  const declared = pkg.fileSha256;
  trace(`the descriptor declares sha256 ${declared}`);
  trace(`the bytes served hash to sha256 ${downloaded} (${bytes.length} bytes)`);
  if (!declared) {
    fail("the descriptor declares no digest for the package");
  }
  if (declared.toLowerCase() !== downloaded) {
    fail(`the bytes served do not hash to the digest the descriptor declares`);
  }

  // 4. The real client: npm installs the very bytes that were hashed.
  mkdirSync(workdir, { recursive: true });
  writeFileSync(
    join(workdir, "package.json"),
    JSON.stringify({ name: "mcp-consumer", version: "1.0.0", private: true }),
  );
  const npmrc = join(workdir, "npmrc");
  const registryPath = new URL(pkg.registryBaseUrl).pathname.replace(/\/+$/, "");
  writeFileSync(
    npmrc,
    [
      `registry=${pkg.registryBaseUrl}`,
      `//127.0.0.1:${new URL(pkg.registryBaseUrl).port}${registryPath}/:_authToken=${token}`,
      "fetch-retries=0",
      "update-notifier=false",
      "",
    ].join("\n"),
  );
  const home = join(workdir, "home");
  mkdirSync(home, { recursive: true });
  trace(`npm install ${tarballUrl}`);
  let output = "";
  try {
    output = execFileSync(
      npm,
      [
        "--userconfig",
        npmrc,
        "--globalconfig",
        join(workdir, "no-global-config"),
        "--cache",
        join(workdir, "cache"),
        "--no-audit",
        "--no-fund",
        "--loglevel=warn",
        "install",
        tarballUrl,
      ],
      { cwd: workdir, env: { ...process.env, HOME: home }, encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] },
    );
  } catch (error) {
    fail(`npm install failed:\n${error.stdout ?? ""}${error.stderr ?? ""}`);
  }
  trace(output.trim());
  const installed = JSON.parse(readFileSync(join(the_installed_path(pkg.identifier), "package.json"), "utf8"));
  trace(`npm installed ${installed.name}@${installed.version}`);
  if (installed.version !== pkg.version) {
    fail(`npm installed ${installed.name}@${installed.version} and the descriptor declares ${pkg.version}`);
  }

  const report = {
    verdict: "PASS",
    server: name,
    version: descriptor.version,
    package: {
      registryType: pkg.registryType,
      identifier: pkg.identifier,
      version: pkg.version,
      tarball: tarballUrl,
    },
    declared_sha256: declared,
    downloaded_sha256: downloaded,
    digest_match: true,
    bytes: bytes.length,
    npm_install: {
      ok: true,
      installed_name: installed.name,
      installed_version: installed.version,
      installed_path: the_installed_path(pkg.identifier),
    },
  };
  process.stdout.write(`${JSON.stringify(report, null, 2)}\n`);
  trace("PASS");
}

main().catch((error) => fail(`the consumer crashed: ${error?.message ?? error}`));
