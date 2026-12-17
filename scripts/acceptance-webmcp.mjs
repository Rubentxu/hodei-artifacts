#!/usr/bin/env node
/**
 * Aceptacion WebMCP de la instalacion viva (HSP-533.4, piloto HSP-531).
 *
 * Levanta Chrome con runtime WebMCP contra la consola del laboratorio,
 * verifica en vivo el registro de las 5 herramientas de solo lectura del
 * piloto, las ejecuta con argumentos derivados de sus esquemas contra
 * datos reales creados antes por REST (repositorio `webmcp-acceptance-*`
 * + artefacto raw + freeze de gestion con el principal administrador) y
 * comprueba que la lectura WebMCP refleja lo creado por REST.
 *
 * Uso:
 *   node scripts/acceptance-webmcp.mjs
 *   # en el worktree de aceptacion, resolviendo playwright-core desde el
 *   # checkout principal hermano (frontend/node_modules):
 *   node .wt/p5334/scripts/acceptance-webmcp.mjs
 *
 * Variables de entorno:
 *   CHROME_BIN                  Ruta al ejecutable de Chrome (prioridad maxima).
 *   CHROME_EXE                  Alias historico de las sondas previas.
 *   WEBMCP_BASE_URL             Origen de la consola
 *                               (defecto: https://artifacts.127-0-0-1.nip.io:30349).
 *   WEBMCP_LAB_IP               IP del lab para --host-resolver-rules MAP
 *                               (defecto: 152.89.239.47; vacio = sin MAP).
 *   HSP5334_ADMIN_TOKEN         Token del principal administrador (nunca impreso).
 *   HSP5334_ADMIN_TOKEN_FILE    Fichero del token si no va por entorno
 *                               (defecto: /tmp/p533-ux-admin-token.txt).
 *   WEBMCP_TRANSCRIPT           Ruta de la transcripcion
 *                               (defecto: /tmp/webmcp-acceptance-transcript.txt).
 *   WEBMCP_FRONTEND_DIR         Directorio frontend para resolver
 *                               playwright-core (defecto: cascada documentada
 *                               en resolvePlaywrightCore).
 *   PLAYWRIGHT_CORE_PATH        Ruta directa al modulo playwright-core.
 *
 * Resolucion de Chrome: $CHROME_BIN, $CHROME_EXE, chrome152 bajo
 * /tmp/ux2026, google-chrome-stable/chromium/chromium-browser del PATH y,
 * por ultimo, las caches de puppeteer/playwright en ~/.cache.
 * Se lanza con --enable-features=WebMCPTesting (sin el, document.modelContext
 * no existe; con el, las 5 herramientas del piloto se registran).
 *
 * Veredictos (stdout y transcripcion, una linea cada uno):
 *   REGISTERED n/5        Herramientas presentes en vivo con nombre y esquema.
 *   EXECUTED n/5          Herramientas ejecutadas devolviendo datos reales.
 *   STATE_VERIFIED si|no  La lectura WebMCP refleja la accion REST previa.
 *   LIMIT <motivo>        Limite declarado (sin runtime, sin Chrome o
 *                         ejecucion bloqueada por el runtime), con el error
 *                         exacto entre comillas cuando lo hay.
 *   RESULTADO VERDE|ROJO
 *
 * Codigo de salida: 0 solo si REGISTERED 5/5, EXECUTED 5/5 y
 * STATE_VERIFIED si. 2 si falta prerrequisito (Chrome, token, modulo o
 * runtime). 3 si el registro/ejecucion/estado no alcanza el criterio.
 * Nunca verde falso: todo bloqueo imprime LIMIT y sale != 0.
 *
 * Forma de invocacion que funciona en Chrome 152 (verificada en vivo):
 *   document.modelContext.executeTool(registeredTool, JSON.stringify(args))
 * - El primer argumento es el objeto RegisteredTool devuelto por getTools();
 *   un nombre string es rechazado ("not of type 'RegisteredTool'").
 * - El segundo argumento debe ser un string JSON; un objeto provoca
 *   "Failed to parse input arguments" (el fallo de las sondas previas).
 * - getTools() no expone `execute` en los objetos devueltos y el dominio
 *   CDP ModelContext no existe en este runtime, asi que no hay bypass:
 *   la unica puerta es executeTool. El harness prueba primero la forma
 *   JSON-string y, si falla, la forma objeto, y registra cual funciono.
 * - getTools() devuelve inputSchema como string JSON serializado; el
 *   harness lo parsea antes de verificarlo.
 * - executeTool resuelve a un string con el sobre MCP en JSON
 *   ({content, structuredContent, isError}); el harness lo parsea antes
 *   de leer el resultado.
 *
 * Seguridad: el token solo viaja por entorno/fichero y dentro de la pagina
 * (Authorization/fetch y el formulario de login). Jamas se imprime, se
 * escribe en la transcripcion ni se commitea. Al salir, el harness cierra
 * su propio Chrome (browser.close en finally).
 */

import { createRequire } from 'node:module';
import { existsSync, readFileSync, readdirSync, statSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const BASE_URL = (process.env.WEBMCP_BASE_URL ?? 'https://artifacts.127-0-0-1.nip.io:30349').replace(/\/+$/, '');
const LAB_HOST = new URL(BASE_URL).hostname;
const LAB_IP = process.env.WEBMCP_LAB_IP ?? '152.89.239.47';
const TRANSCRIPT_PATH = process.env.WEBMCP_TRANSCRIPT ?? '/tmp/webmcp-acceptance-transcript.txt';
const EXPECTED_TOOLS = [
  'artifact_search',
  'artifact_detail',
  'deployment_capabilities',
  'account_usage',
  'artifact_usage',
];

const transcriptLines = [];
function say(line) {
  const text = String(line);
  console.log(text);
  transcriptLines.push(text);
}
function flushTranscript() {
  try {
    writeFileSync(TRANSCRIPT_PATH, transcriptLines.join('\n') + '\n', 'utf8');
  } catch {
    // La transcripcion es evidencia, no el criterio: si no se puede
    // escribir, el veredicto por stdout sigue mandando.
  }
}
function fail(code, verdictLines, limitReason) {
  for (const line of verdictLines) say(line);
  if (limitReason) say(`LIMIT ${limitReason}`);
  say('RESULTADO ROJO');
  process.exitCode = code;
}

/** El token del administrador: entorno o fichero, nunca impreso. */
function readAdminToken() {
  const fromEnv = process.env.HSP5334_ADMIN_TOKEN;
  if (fromEnv && fromEnv.trim() !== '') return fromEnv.trim();
  const file = process.env.HSP5334_ADMIN_TOKEN_FILE ?? '/tmp/p533-ux-admin-token.txt';
  try {
    const value = readFileSync(file, 'utf8').trim();
    return value === '' ? undefined : value;
  } catch {
    return undefined;
  }
}

function isExecutableFile(path) {
  try {
    return existsSync(path) && statSync(path).isFile();
  } catch {
    return false;
  }
}

/** Chrome: $CHROME_BIN, $CHROME_EXE, chrome152 en /tmp/ux2026, PATH, caches. */
function resolveChrome() {
  const candidates = [];
  if (process.env.CHROME_BIN) candidates.push(process.env.CHROME_BIN);
  if (process.env.CHROME_EXE) candidates.push(process.env.CHROME_EXE);
  try {
    const base = '/tmp/ux2026/chrome152/chrome';
    for (const entry of readdirSync(base)) {
      candidates.push(join(base, entry, 'chrome-linux64', 'chrome'));
    }
  } catch {
    // Sin chrome152 local: sigue la cascada.
  }
  for (const name of ['google-chrome-stable', 'chromium', 'chromium-browser']) {
    for (const dir of (process.env.PATH ?? '').split(':')) {
      if (dir !== '') candidates.push(join(dir, name));
    }
  }
  try {
    const puppeteerBase = join(process.env.HOME ?? '', '.cache', 'puppeteer', 'chrome');
    for (const entry of readdirSync(puppeteerBase)) {
      candidates.push(join(puppeteerBase, entry, 'chrome-linux64', 'chrome'));
    }
  } catch {
    // Sin cache de puppeteer: sigue la cascada.
  }
  try {
    const playwrightBase = join(process.env.HOME ?? '', '.cache', 'ms-playwright');
    for (const entry of readdirSync(playwrightBase)) {
      candidates.push(join(playwrightBase, entry, 'chrome-linux', 'chrome'));
    }
  } catch {
    // Sin cache de playwright: la cascada termina aqui.
  }
  return candidates.find(isExecutableFile);
}

/**
 * playwright-core: $PLAYWRIGHT_CORE_PATH, $WEBMCP_FRONTEND_DIR, el frontend
 * del propio repo (scripts/..) y el del checkout principal hermano cuando
 * el script corre desde un worktree (.wt/<nombre>/scripts/../../frontend).
 */
function resolvePlaywrightCore() {
  const scriptDir = dirname(fileURLToPath(import.meta.url));
  const repoRoot = dirname(scriptDir);
  const attempts = [];
  if (process.env.PLAYWRIGHT_CORE_PATH) attempts.push(process.env.PLAYWRIGHT_CORE_PATH);
  const frontendDirs = [];
  if (process.env.WEBMCP_FRONTEND_DIR) frontendDirs.push(process.env.WEBMCP_FRONTEND_DIR);
  frontendDirs.push(join(repoRoot, 'frontend'), join(repoRoot, '..', '..', 'frontend'));
  for (const dir of frontendDirs) attempts.push(join(dir, 'node_modules', 'playwright-core'));
  for (const attempt of attempts) {
    try {
      const requireFrom = createRequire(join(attempt, '..', '..', 'package.json'));
      const mod = requireFrom(attempt);
      if (mod && mod.chromium) return { chromium: mod.chromium, resolvedFrom: attempt };
    } catch {
      // Sigue la cascada.
    }
  }
  return undefined;
}

/** El esquema que devuelve getTools() puede venir como objeto o como string JSON. */
function parseSchema(raw) {
  if (raw && typeof raw === 'object') return raw;
  if (typeof raw === 'string') {
    try {
      const parsed = JSON.parse(raw);
      return parsed && typeof parsed === 'object' ? parsed : undefined;
    } catch {
      return undefined;
    }
  }
  return undefined;
}

function errorText(error) {
  return String((error && error.message) || error).replace(/\s+/g, ' ').slice(0, 300);
}

function parseToolText(result) {
  if (!result || typeof result !== 'object') return { data: undefined, isError: true, note: 'resultado no objeto' };
  const content = Array.isArray(result.content) ? result.content : [];
  const text = content.map((part) => (part && typeof part.text === 'string' ? part.text : '')).join('');
  let data;
  try {
    data = text === '' ? undefined : JSON.parse(text);
  } catch {
    data = undefined;
  }
  if (data === undefined && result.structuredContent !== undefined) data = result.structuredContent;
  return { data, isError: result.isError === true, note: `content_len=${text.length}` };
}

/**
 * Preparacion REST dentro de la pagina (mismo origen que la consola):
 * crea el repositorio raw, publica y descarga un artefacto unico por
 * corrida y declara el freeze de gestion con el principal administrador.
 * Devuelve solo estados y cabeceras cortas; el token nunca sale de aqui.
 */
async function restPreparation(page, token, repoName, assetPath, runToken) {
  return page.evaluate(
    async ({ token: tok, repoName: repo, assetPath: asset, runToken: run }) => {
      const H = { Authorization: 'Bearer ' + tok };
      const HJ = { ...H, 'Content-Type': 'application/json' };
      const out = {};
      const read = async (response) => {
        const text = await response.text().catch(() => '');
        return { status: response.status, head: text.slice(0, 240) };
      };
      out.capabilities = (await read(await fetch('/api/v1/capabilities', { headers: H }))).status;
      const created = await fetch('/api/v1/catalog/repositories', {
        method: 'POST',
        headers: HJ,
        body: JSON.stringify({ name: repo, format: 'raw', mode: 'hosted' }),
      });
      const createdRead = await read(created);
      out.createRepository = createdRead.status;
      out.createHead = createdRead.head;
      const published = await fetch(`/repository/${encodeURIComponent(repo)}/${asset}`, {
        method: 'PUT',
        headers: { ...H, 'Content-Type': 'text/plain' },
        body: `webmcp acceptance hsp-533.4 run ${run}\n`,
      });
      const publishedRead = await read(published);
      out.publish = publishedRead.status;
      out.publishHead = publishedRead.head;
      const downloaded = await fetch(`/repository/${encodeURIComponent(repo)}/${asset}`, { headers: H });
      const downloadedRead = await read(downloaded);
      out.download = downloadedRead.status;
      out.downloadBytes = downloadedRead.head.length;
      const configBefore = await (await fetch(`/api/v1/catalog/repositories/${encodeURIComponent(repo)}/configuration`, { headers: H })).json().catch(() => ({}));
      out.configVersion = typeof configBefore.version === 'number' ? configBefore.version : null;
      const freezeHeaders = { ...HJ };
      if (out.configVersion !== null) freezeHeaders['If-Match'] = `"${out.configVersion}"`;
      const frozen = await fetch(`/api/v1/catalog/repositories/${encodeURIComponent(repo)}/freeze`, {
        method: 'PUT',
        headers: freezeHeaders,
        body: JSON.stringify({ scope: 'all', reason: `webmcp acceptance hsp-533.4 run ${run}` }),
      });
      const frozenRead = await read(frozen);
      out.freeze = frozenRead.status;
      out.freezeHead = frozenRead.head;
      out.configAfter = (await fetch(`/api/v1/catalog/repositories/${encodeURIComponent(repo)}/configuration`, { headers: H })).status;
      return out;
    },
    { token, repoName, assetPath, runToken }
  );
}

/**
 * Ejecuta una herramienta por la puerta del runtime. Prueba primero la
 * forma verificada en Chrome 152 (RegisteredTool, string JSON) y despues
 * la forma objeto de las sondas previas; registra cual respondio. Los
 * resultados grandes se resumen en la pagina para no volcar cientos de
 * KB a la transcripcion.
 */
async function executeTool(page, toolName, args) {
  return page.evaluate(
    async ({ toolName: name, args: input }) => {
      const mc = document.modelContext;
      const tools = await mc.getTools();
      const tool = tools.find((candidate) => candidate.name === name);
      if (!tool) return { form: 'none', error: `herramienta ${name} ausente en getTools()`, isError: true };
      const forms = [
        ['RegisteredTool+JSONstring', () => mc.executeTool(tool, JSON.stringify(input))],
        ['RegisteredTool+objeto', () => mc.executeTool(tool, input)],
      ];
      let lastError = '';
      for (const [form, invoke] of forms) {
        try {
          const rawResult = await invoke();
          // Chrome 152 devuelve un string con el sobre MCP en JSON
          // ({content, structuredContent, isError}), no el objeto.
          let result = rawResult;
          if (typeof rawResult === 'string') {
            try {
              result = JSON.parse(rawResult);
            } catch {
              result = { content: [{ type: 'text', text: rawResult }] };
            }
          }
          const content = Array.isArray(result?.content) ? result.content : [];
          const text = content.map((part) => (part && typeof part.text === 'string' ? part.text : '')).join('');
          let data;
          try {
            data = text === '' ? undefined : JSON.parse(text);
          } catch {
            data = undefined;
          }
          if (data === undefined && result?.structuredContent !== undefined) data = result.structuredContent;
          if (data === undefined && result && typeof result === 'object' && !Array.isArray(result.content)) data = result;
          const summarised =
            data && typeof data === 'object' && text.length > 200000
              ? { truncated: true, keys: Object.keys(data) }
              : data;
          return { form, error: '', isError: result?.isError === true, note: `content_len=${text.length}`, data: summarised, textHead: text.slice(0, 300) };
        } catch (error) {
          lastError = String((error && error.message) || error).slice(0, 300);
        }
      }
      return { form: 'none', error: lastError, isError: true };
    },
    { toolName, args }
  );
}

/** Argumentos desde el esquema vivo: solo claves declaradas en properties. */
function argsFromSchema(schema, values) {
  const properties = (schema && schema.properties) || {};
  const args = {};
  for (const key of Object.keys(values)) {
    if (Object.prototype.hasOwnProperty.call(properties, key) && values[key] !== undefined) {
      args[key] = values[key];
    }
  }
  return args;
}

async function main() {
  say(`HSP-533.4 aceptacion WebMCP contra ${BASE_URL}`);
  const token = readAdminToken();
  if (!token) {
    fail(2, ['REGISTERED 0/5', 'EXECUTED 0/5', 'STATE_VERIFIED no'], 'sin token de administrador: define HSP5334_ADMIN_TOKEN o HSP5334_ADMIN_TOKEN_FILE');
    return;
  }
  const chromePath = resolveChrome();
  if (!chromePath) {
    fail(2, ['REGISTERED 0/5', 'EXECUTED 0/5', 'STATE_VERIFIED no'], 'sin Chrome usable: define CHROME_BIN con un Chrome 152 (o compatible) en esta maquina');
    return;
  }
  const resolved = resolvePlaywrightCore();
  if (!resolved) {
    fail(2, ['REGISTERED 0/5', 'EXECUTED 0/5', 'STATE_VERIFIED no'], 'sin playwright-core: instala dependencias del frontend o define WEBMCP_FRONTEND_DIR/PLAYWRIGHT_CORE_PATH');
    return;
  }
  say(`CHROME ${chromePath}`);
  say(`PLAYWRIGHT_CORE ${resolved.resolvedFrom}`);
  const runToken = `${Date.now().toString(36)}${Math.floor(Math.random() * 0xffff).toString(16)}`;
  const textToken = `w${runToken}`;
  const repoName = `webmcp-acceptance-${runToken}`;
  const assetPath = `webmcp-acceptance/${runToken}/hello.txt`;
  say(`RUN repo=${repoName} asset=${assetPath} text=${textToken}`);

  const launchArgs = ['--no-sandbox', '--enable-features=WebMCPTesting'];
  if (LAB_IP !== '') launchArgs.push(`--host-resolver-rules=MAP ${LAB_HOST} ${LAB_IP}`);
  let browser;
  try {
    browser = await resolved.chromium.launch({ executablePath: chromePath, headless: true, args: launchArgs });
    const context = await browser.newContext({ ignoreHTTPSErrors: true, viewport: { width: 1440, height: 900 } });
    const page = await context.newPage();
    const pageErrors = [];
    page.on('pageerror', (error) => pageErrors.push(errorText(error)));
    await page.goto(`${BASE_URL}/login`, { waitUntil: 'networkidle', timeout: 45000 });
    await page.fill('#access-token', token);
    await page.click('button[type=submit]');
    await page.waitForTimeout(2500);
    say(`LOGIN url=${page.url()}`);

    const runtime = await page.evaluate(() => ({
      hasModelContext: typeof document.modelContext === 'object' && document.modelContext !== null,
      hasRegisterTool: typeof document.modelContext?.registerTool === 'function',
      hasGetTools: typeof document.modelContext?.getTools === 'function',
      hasExecuteTool: typeof document.modelContext?.executeTool === 'function',
    })).catch((error) => ({ error: errorText(error) }));
    say(`RUNTIME ${JSON.stringify(runtime)}`);
    if (!runtime.hasGetTools || !runtime.hasExecuteTool) {
      fail(2, ['REGISTERED 0/5', 'EXECUTED 0/5', 'STATE_VERIFIED no'], `runtime WebMCP ausente en Chrome para ${BASE_URL} (hace falta --enable-features=WebMCPTesting y origen seguro)`);
      return;
    }

    for (let attempt = 0; attempt < 30; attempt += 1) {
      const count = await page.evaluate(async () => {
        try {
          const tools = await document.modelContext.getTools();
          return Array.isArray(tools) ? tools.length : 0;
        } catch {
          return 0;
        }
      });
      if (count >= EXPECTED_TOOLS.length) break;
      if (attempt === 29) say(`REGISTER_WAIT timeout 30s esperando las 5 herramientas (ultimo conteo=${count})`);
      await page.waitForTimeout(1000);
    }
    const liveTools = await page.evaluate(async () => {
      const tools = await document.modelContext.getTools();
      return tools.map((tool) => ({ name: tool.name, schema: typeof tool.inputSchema === 'string' ? tool.inputSchema : JSON.stringify(tool.inputSchema ?? null) }));
    });
    const schemas = {};
    let registered = 0;
    for (const expected of EXPECTED_TOOLS) {
      const found = liveTools.find((tool) => tool.name === expected);
      const schema = found ? parseSchema(found.schema) : undefined;
      if (schema) schemas[expected] = schema;
      const ok = Boolean(found && schema && schema.type === 'object' && schema.properties && typeof schema.properties === 'object');
      if (ok) registered += 1;
      const required = schema && Array.isArray(schema.required) ? schema.required.join(',') : '-';
      say(`TOOL ${expected} registered=${ok ? 'si' : 'no'} props=${schema ? Object.keys(schema.properties).join(',') : '-'} required=${required}`);
    }
    say(`REGISTERED ${registered}/5`);

    const rest = await restPreparation(page, token, repoName, assetPath, runToken);
    say(`REST capabilities=${rest.capabilities} createRepository=${rest.createRepository} publish=${rest.publish} download=${rest.download} freeze=${rest.freeze} configAfter=${rest.configAfter}`);
    say(`REST freezeHead ${String(rest.freezeHead).replace(/\s+/g, ' ').slice(0, 200)}`);
    const restCreated = rest.createRepository === 201 || rest.createRepository === 409;
    const restPublished = rest.publish === 200 || rest.publish === 201;
    if (!restCreated || !restPublished) {
      fail(3, ['EXECUTED 0/5', 'STATE_VERIFIED no'], `preparacion REST no confirmada (createRepository=${rest.createRepository}, publish=${rest.publish}); sin artefacto real no hay ejecucion honesta`);
      return;
    }

    const executed = {};
    const forms = {};
    let lastExecError = '';
    async function runTool(name, values) {
      const args = argsFromSchema(schemas[name], values);
      const outcome = await executeTool(page, name, args);
      forms[name] = outcome.form;
      if (outcome.error) lastExecError = outcome.error;
      const parsed = outcome.error ? { data: undefined, isError: true } : parseToolText({ content: [{ type: 'text', text: typeof outcome.data === 'string' ? outcome.data : '' }], isError: outcome.isError, structuredContent: outcome.data });
      const data = outcome.data !== undefined ? outcome.data : parsed.data;
      const isError = outcome.error ? true : outcome.isError === true || parsed.isError;
      say(`EXEC ${name} form=${outcome.form} isError=${isError} ${outcome.note ?? ''} args=${JSON.stringify(args)}`);
      if (outcome.error) say(`EXEC_ERR ${name} "${outcome.error}"`);
      if (outcome.textHead) say(`EXEC_HEAD ${name} ${String(outcome.textHead).replace(/\s+/g, ' ').slice(0, 240)}`);
      return { data, isError, args };
    }

    const capabilitiesRun = await runTool('deployment_capabilities', {});
    const capabilitiesData = capabilitiesRun.data;
    executed.deployment_capabilities = Boolean(
      !capabilitiesRun.isError &&
        capabilitiesData &&
        typeof capabilitiesData === 'object' &&
        (Array.isArray(capabilitiesData.capabilities?.formats) || (capabilitiesData.truncated === true && Array.isArray(capabilitiesData.keys) && capabilitiesData.keys.includes('capabilities')))
    );

    const usageRun = await runTool('account_usage', {});
    executed.account_usage = Boolean(
      !usageRun.isError && usageRun.data && typeof usageRun.data === 'object' && Object.keys(usageRun.data).length > 0
    );
    say(`ACCOUNT_USAGE keys=${usageRun.data && typeof usageRun.data === 'object' ? Object.keys(usageRun.data).join(',') : '-'}`);

    const searchRun = await runTool('artifact_search', { repository: repoName, text: textToken, limit: 5 });
    let searchData = searchRun.data;
    if (!searchRun.isError && Array.isArray(searchData?.results) && searchData.results.length === 0) {
      say('SEARCH_VACIO reintento solo con repository');
      const retryRun = await runTool('artifact_search', { repository: repoName, limit: 5 });
      if (!retryRun.isError && Array.isArray(retryRun.data?.results) && retryRun.data.results.length > 0) searchData = retryRun.data;
    }
    const hits = Array.isArray(searchData?.results) ? searchData.results : [];
    const hit = hits.find((candidate) => candidate && candidate.repository === repoName && String(candidate.asset_path ?? '').includes(runToken)) ?? hits[0];
    executed.artifact_search = Boolean(!searchRun.isError && hit && hit.repository === repoName && String(hit.asset_path ?? '').includes(runToken));
    say(`SEARCH hits=${hits.length} hitRepo=${hit?.repository ?? '-'} hitAsset=${hit?.asset_path ?? '-'}`);

    let detailRun;
    let detailAssetTried = '';
    if (hit) {
      const pathCandidates = [String(hit.asset_path), String(hit.asset_path).replace(new RegExp(`^${repoName}/`), '')];
      for (const candidatePath of [...new Set(pathCandidates)]) {
        detailAssetTried = candidatePath;
        detailRun = await runTool('artifact_detail', { repository: hit.repository ?? repoName, path: candidatePath });
        if (!detailRun.isError && detailRun.data && detailRun.data.asset_path) break;
      }
    }
    executed.artifact_detail = Boolean(!detailRun?.isError && detailRun?.data && detailRun.data.repository === repoName && String(detailRun.data.asset_path ?? '').includes(runToken));

    const digestHit = detailRun?.data?.digest ?? hit?.digest;
    const digestValues = [];
    if (digestHit && digestHit.algorithm && digestHit.value) digestValues.push(`${digestHit.algorithm}:${digestHit.value}`, digestHit.value);
    let artifactUsageRun;
    for (const digestValue of digestValues) {
      artifactUsageRun = await runTool('artifact_usage', { repository: repoName, digest: digestValue });
      if (!artifactUsageRun.isError && artifactUsageRun.data && typeof artifactUsageRun.data === 'object' && Object.keys(artifactUsageRun.data).length > 0) break;
    }
    executed.artifact_usage = Boolean(
      !artifactUsageRun?.isError && artifactUsageRun?.data && typeof artifactUsageRun.data === 'object' && Object.keys(artifactUsageRun.data).length > 0
    );
    say(`ARTIFACT_USAGE keys=${artifactUsageRun?.data && typeof artifactUsageRun.data === 'object' ? Object.keys(artifactUsageRun.data).join(',') : '-'}`);

    const executedCount = EXPECTED_TOOLS.filter((name) => executed[name]).length;
    const stateVerified = Boolean(executed.artifact_search && executed.artifact_detail);
    if (stateVerified) {
      say(`STATE_OBSERVABLE busqueda WebMCP devuelve hit repository=${hit.repository} asset_path=${hit.asset_path} (artefacto creado por REST PUT /repository/${repoName}/${assetPath}) y detalle WebMCP path=${detailAssetTried} asset_path=${detailRun.data.asset_path}`);
    }
    say(`FORMS ${JSON.stringify(forms)}`);
    say(`PAGE_ERRORS count=${pageErrors.length} ${pageErrors.slice(0, 3).join(' | ').slice(0, 240)}`);
    say(`EXECUTED ${executedCount}/5`);
    say(`STATE_VERIFIED ${stateVerified ? 'si' : 'no'}`);
    if (registered === 5 && executedCount === 5 && stateVerified) {
      say('RESULTADO VERDE');
      process.exitCode = 0;
      return;
    }
    const blocked = [...new Set(Object.values(forms).filter((form) => form === 'none'))].length > 0;
    fail(
      3,
      [],
      blocked
        ? `ejecucion bloqueada por el runtime WebMCP; ultimo error exacto: "${lastExecError || 'sin detalle'}" (REGISTERED ${registered}/5, EXECUTED ${executedCount}/5)`
        : `criterio no alcanzado (REGISTERED ${registered}/5, EXECUTED ${executedCount}/5, STATE_VERIFIED ${stateVerified ? 'si' : 'no'}); ver lineas EXEC/SEARCH de esta transcripcion`
    );
  } catch (error) {
    say(`HARNESS_ERR ${errorText(error)}`);
    fail(3, ['EXECUTED 0/5', 'STATE_VERIFIED no'], `fallo del harness: "${errorText(error)}"`);
  } finally {
    if (browser) await browser.close().catch(() => undefined);
  }
}

try {
  await main();
} catch (error) {
  say(`HARNESS_ERR ${errorText(error)}`);
  process.exitCode = 3;
} finally {
  say(`TRANSCRIPT ${TRANSCRIPT_PATH}`);
  flushTranscript();
}
process.exit(process.exitCode ?? 0);
