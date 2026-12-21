/**
 * Native client connection recipes for console repositories.
 *
 * Recipes reuse the verified routes, client versions, and verification
 * status declared in `docs/community/ecosystems.md` (HSP-243) and resolve
 * their base URL strictly from a validated authority (HSP-238).
 *
 * Security invariants:
 * - Never embed hardcoded tokens or secrets (always reference env vars).
 * - Never disable TLS, checksum, or signature verification.
 * - Never read or trust unvalidated forwarded headers.
 */

import type {
  CellConformance,
  RepositoryFormat,
  RepositoryMode,
  RepositorySummary,
} from '../api/types';

export type VerificationStatus = 'VERIFIED' | 'NOT_RUN';

export type BaseUrlSource = 'configured' | 'browser';

export interface ValidatedOrigin {
  baseUrl: string;
  authority: string;
}

export interface ValidatedBaseUrl extends ValidatedOrigin {
  source: BaseUrlSource;
}

export interface ClientRecipeStep {
  title: string;
  command: string;
}

export interface ClientRecipe {
  format: RepositoryFormat;
  mode: RepositoryMode;
  clientLabel: string;
  clientVersion: string;
  verificationStatus: VerificationStatus;
  endpointUrl: string;
  credentialGuidance: string;
  readOnly: boolean;
  steps: ClientRecipeStep[];
  /** The wire dialect of the cell this recipe was generated for, when known. */
  dialect?: string;
}

/**
 * The facts of the capability cell a recipe is generated for: the
 * protocol dialect the cell speaks and the conformance observed on
 * this deployment for that very cell. A recipe built without them is
 * a guide only and accredits nothing.
 */
export interface CellRecipeContext {
  dialect?: string;
  conformance?: CellConformance | null;
}

const MAX_AUTHORITY_LENGTH = 255;

const hasControlOrWhitespace = (value: string): boolean => {
  if (/\s/.test(value)) {
    return true;
  }
  for (let i = 0; i < value.length; i += 1) {
    const code = value.charCodeAt(i);
    if (code < 0x20 || code === 0x7f) {
      return true;
    }
  }
  return false;
};

/**
 * Validates that a candidate origin is a clean `http` or `https` authority
 * without credentials, path, query, fragment, or control characters.
 */
export const validateOrigin = (
  raw: string | null | undefined
): ValidatedOrigin | null => {
  if (typeof raw !== 'string') {
    return null;
  }
  const trimmed = raw.trim();
  if (!trimmed || hasControlOrWhitespace(trimmed)) {
    return null;
  }

  let parsed: URL;
  try {
    parsed = new URL(trimmed);
  } catch {
    return null;
  }

  const protocol = parsed.protocol.toLowerCase();
  if (protocol !== 'http:' && protocol !== 'https:') {
    return null;
  }
  if (parsed.username !== '' || parsed.password !== '') {
    return null;
  }
  if (parsed.pathname !== '/' && parsed.pathname !== '') {
    return null;
  }
  if (parsed.search !== '' || parsed.hash !== '') {
    return null;
  }
  if (!parsed.host || parsed.host.length > MAX_AUTHORITY_LENGTH) {
    return null;
  }

  return {
    baseUrl: `${protocol}//${parsed.host}`,
    authority: parsed.host,
  };
};

const originParts = (origin: ValidatedOrigin) => {
  const parsed = new URL(origin.baseUrl);
  return {
    protocol: parsed.protocol,
    hostname: parsed.hostname,
    // `URL` normalizes a default port away, so a present port is always a
    // non-default one the deployment really published.
    port: parsed.port,
  };
};

/**
 * Resolves the base URL from a configured public URL first, falling back to
 * `window.location.origin` only when it passes authority validation.
 *
 * One exception: when the configured origin names the same scheme and host
 * as the browser origin but carries no port, and the browser origin carries
 * a non-default port, the port the console was actually reached on wins.
 * The console and the API share one origin in this product, so that port
 * is the effective published port; a configured origin without a port
 * would otherwise copy a URL that nothing answers on. An explicit
 * configured port, a different host, or a different scheme still wins.
 */
export const resolveValidatedBaseUrl = (
  configuredPublicUrl?: string | null,
  browserOrigin?: string | null
): ValidatedBaseUrl | null => {
  const fallbackCandidate =
    browserOrigin !== undefined
      ? browserOrigin
      : typeof window !== 'undefined'
        ? window.location.origin
        : null;
  const browser = validateOrigin(fallbackCandidate);
  // `URL` normalizes an explicit default port (:443/:80) away, so detect it
  // on the raw configured string before validation loses it.
  const configuredHasExplicitPort =
    typeof configuredPublicUrl === 'string' &&
    /:\d+\/?$/.test(configuredPublicUrl.trim());
  const configured = validateOrigin(configuredPublicUrl);
  if (configured) {
    if (browser) {
      const configuredParts = originParts(configured);
      const browserParts = originParts(browser);
      if (
        configuredParts.protocol === browserParts.protocol &&
        configuredParts.hostname === browserParts.hostname &&
        configuredParts.port === '' &&
        !configuredHasExplicitPort &&
        browserParts.port !== ''
      ) {
        return { ...browser, source: 'browser' };
      }
    }
    return { ...configured, source: 'configured' };
  }

  if (browser) {
    return { ...browser, source: 'browser' };
  }

  return null;
};

/**
 * Explains, in one sentence, why the recipes may name a different origin
 * than the one the browser is showing.
 *
 * Returns `null` when the recipe origin is exactly the browser origin, so
 * the common case stays silent. When the configured published origin wins
 * over a different browser origin (a local tunnel, a development server, a
 * localhost page), the recipient of a copied recipe needs to know that the
 * tunnel address is local to this machine and that the recipe destination
 * is the published one. The note names both origins and never rewrites
 * either of them.
 */
export const recipeOriginNote = (
  resolved: ValidatedBaseUrl,
  browserOrigin?: string | null
): string | null => {
  const fallbackCandidate =
    browserOrigin !== undefined
      ? browserOrigin
      : typeof window !== 'undefined'
        ? window.location.origin
        : null;
  const browser = validateOrigin(fallbackCandidate);
  if (!browser || browser.baseUrl === resolved.baseUrl) {
    return null;
  }
  if (resolved.source !== 'configured') {
    return null;
  }
  return (
    `You opened the console at ${browser.baseUrl}, but recipes point to the ` +
    `published origin ${resolved.baseUrl}. Run the copied commands from a ` +
    `machine that can reach ${resolved.authority}: the address in your ` +
    `browser only works on this machine.`
  );
};

/** Narrows an open wire modality to the local recipe vocabulary without dictionary lookup. */
export const isRepositoryMode = (mode: string): mode is RepositoryMode =>
  mode === 'hosted' || mode === 'proxy' || mode === 'group';

/** The formats that carry a native client recipe in this console. */
const RECIPE_FORMATS: ReadonlySet<string> = new Set([
  'raw',
  'oci',
  'maven2',
  'npm',
  'pypi',
  'cargo',
  'nuget',
  'go',
  'apt',
  'rpm',
  'helm',
]);

/** Whether a dialect name refuses the cell instead of speaking a protocol. */
const isUnsupportedDialect = (dialect?: string): boolean =>
  dialect !== undefined &&
  dialect !== '' &&
  (dialect.includes('unsupported') || dialect === 'unsupported');

/**
 * The dialects this console knows how to generate a Helm recipe for,
 * under the names the capabilities matrix actually serves: the
 * classic chart index and the OCI distribution surface. An empty or
 * absent dialect comes from a legacy payload without per-cell
 * operations (`legacyCellOf`); the `helm` format itself is the
 * classic one, so that case keeps generating the classic recipe. Any
 * other non-empty dialect is unknown here: the commands it would
 * need are not invented, and no badge may name a protocol the
 * commands do not speak.
 */
const KNOWN_HELM_DIALECTS: ReadonlySet<string> = new Set([
  'helm-classic-index',
  'oci-distribution',
]);

const isKnownHelmDialect = (dialect?: string): boolean =>
  dialect === undefined || dialect === '' || KNOWN_HELM_DIALECTS.has(dialect);

/**
 * Whether a cell has a client recipe, decided before any click so the
 * UI can explain an absence instead of failing after the user acts. A
 * dialect that refuses the cell (`unsupported`) has no recipe either,
 * and neither does a Helm dialect this console does not know.
 */
export const hasClientRecipe = (
  format: string,
  mode: string,
  dialect?: string
): boolean =>
  RECIPE_FORMATS.has(format) &&
  isRepositoryMode(mode) &&
  !isUnsupportedDialect(dialect) &&
  (format !== 'helm' || isKnownHelmDialect(dialect));

/**
 * The accreditation a recipe may claim: `VERIFIED` only when this
 * deployment's observed conformance verifies this very cell. The
 * guide itself never accredits the installation it was copied to.
 */
const verificationStatusOf = (cell?: CellRecipeContext): VerificationStatus =>
  cell?.conformance?.verified === true ? 'VERIFIED' : 'NOT_RUN';

/**
 * Builds the contextual native client recipe for a repository's format and
 * modality using a validated base URL. When the caller knows the
 * capability cell (its dialect and observed conformance), the recipe
 * speaks that cell's protocol and accredits only what this deployment
 * observed for that cell.
 */
export const buildClientRecipe = (
  repository: Pick<RepositorySummary, 'name' | 'format' | 'mode'>,
  rawBaseUrl: string,
  cell?: CellRecipeContext
): ClientRecipe => {
  const origin = validateOrigin(rawBaseUrl);
  if (!origin) {
    throw new Error('Cannot build client recipe without a validated base URL');
  }

  const { baseUrl, authority } = origin;
  const repo = encodeURIComponent(repository.name);
  const { format, mode } = repository;
  if (!isRepositoryMode(mode)) {
    throw new Error(`Unsupported repository mode: ${mode}`);
  }
  // The gate cannot live only in the explorer: a dialect that refuses
  // the cell, or a Helm dialect this console does not know, generates
  // no recipe here either. The dialog already renders that absence.
  if (isUnsupportedDialect(cell?.dialect)) {
    throw new Error(
      `No native client recipe is available for ${format} with dialect ${cell?.dialect}`
    );
  }
  const readOnly = mode !== 'hosted';

  switch (format) {
    case 'maven2': {
      const endpointUrl = `${baseUrl}/repository/${repo}`;
      const serverXml = [
        '<settings>',
        '  <servers>',
        '    <server>',
        `      <id>hodei-${repo}</id>`,
        '      <configuration>',
        '        <httpHeaders>',
        '          <httpHeader>',
        '            <name>Authorization</name>',
        '            <value>Bearer ${env.HODEI_TOKEN}</value>',
        '          </httpHeader>',
        '        </httpHeaders>',
        '      </configuration>',
        '    </server>',
        '  </servers>',
        '</settings>',
      ].join('\n');

      return {
        format,
        mode,
        clientLabel: 'Apache Maven',
        clientVersion: '3.9+',
        verificationStatus: verificationStatusOf(cell),
        dialect: cell?.dialect,
        endpointUrl,
        credentialGuidance:
          'Store your token in ~/.m2/settings.xml (permissions 600) with Authorization: Bearer ${env.HODEI_TOKEN}. Never place tokens in URLs or CLI arguments.',
        readOnly,
        steps: [
          {
            title: 'Configure ~/.m2/settings.xml',
            command: serverXml,
          },
          readOnly
            ? {
                title: `Resolve dependencies (${mode}, read-only)`,
                command: `mvn dependency:resolve -DremoteRepositories=hodei-${repo}::default::${endpointUrl}`,
              }
            : {
                title: 'Publish or resolve artifacts (hosted)',
                command: `mvn deploy -DaltDeploymentRepository=hodei-${repo}::${endpointUrl}`,
              },
        ],
      };
    }

    case 'npm': {
      const endpointUrl = `${baseUrl}/npm/${repo}`;
      return {
        format,
        mode,
        clientLabel: 'npm',
        clientVersion: '10+',
        verificationStatus: verificationStatusOf(cell),
        dialect: cell?.dialect,
        endpointUrl,
        credentialGuidance: `Configure .npmrc with //${authority}/npm/${repo}/:_authToken=\${HODEI_TOKEN}. Keep TLS active in production.`,
        readOnly,
        steps: [
          {
            title: 'Configure .npmrc',
            command: [
              `//${authority}/npm/${repo}/:_authToken=\${HODEI_TOKEN}`,
              `registry=${endpointUrl}/`,
            ].join('\n'),
          },
          readOnly
            ? {
                title: `Install packages (${mode}, read-only)`,
                command: `npm install <package> --registry=${endpointUrl}/`,
              }
            : {
                title: 'Publish and install packages (hosted)',
                command: [
                  `npm publish --registry=${endpointUrl}/`,
                  `npm install <package> --registry=${endpointUrl}/`,
                ].join('\n'),
              },
        ],
      };
    }

    case 'pypi': {
      const endpointUrl = `${baseUrl}/pypi/${repo}/simple/`;
      const uploadUrl = `${baseUrl}/pypi/${repo}/`;
      return {
        format,
        mode,
        clientLabel: 'pip / twine',
        clientVersion: '24+ / 5+',
        verificationStatus: verificationStatusOf(cell),
        dialect: cell?.dialect,
        endpointUrl,
        credentialGuidance:
          'Export TWINE_USERNAME=__token__ and TWINE_PASSWORD="${HODEI_TOKEN}" (or configure ~/.pypirc with mode 600) over HTTPS.',
        readOnly,
        steps: readOnly
          ? [
              {
                title: `Install packages (${mode}, read-only)`,
                command: `pip install --index-url "${endpointUrl}" <package>`,
              },
            ]
          : [
              {
                title: 'Upload distributions with twine (hosted)',
                command: `TWINE_USERNAME=__token__ TWINE_PASSWORD="\${HODEI_TOKEN}" twine upload --repository-url "${uploadUrl}" dist/*`,
              },
              {
                title: 'Install packages with pip (PEP 503)',
                command: `pip install --index-url "${endpointUrl}" <package>`,
              },
            ],
      };
    }

    case 'oci': {
      const endpointUrl = `${baseUrl}/v2/${repo}`;
      return {
        format,
        mode,
        clientLabel: 'docker / podman / oras',
        clientVersion: '26+ / 5+ / 1.2+',
        verificationStatus: verificationStatusOf(cell),
        dialect: cell?.dialect,
        endpointUrl,
        credentialGuidance: `Authenticate with docker login ${authority} using your system credential helper over HTTPS.`,
        readOnly,
        steps: [
          {
            title: 'Authenticate registry',
            command: `docker login ${authority}`,
          },
          readOnly
            ? {
                title: `Pull OCI artifact (${mode}, read-only)`,
                command: `docker pull ${authority}/${repo}/<image>:<tag>`,
              }
            : {
                title: 'Push and pull OCI artifact (hosted)',
                command: [
                  `docker push ${authority}/${repo}/<image>:<tag>`,
                  `docker pull ${authority}/${repo}/<image>:<tag>`,
                ].join('\n'),
              },
        ],
      };
    }

    case 'raw': {
      const endpointUrl = `${baseUrl}/repository/${repo}`;
      return {
        format,
        mode,
        clientLabel: 'curl',
        clientVersion: '8+',
        verificationStatus: verificationStatusOf(cell),
        dialect: cell?.dialect,
        endpointUrl,
        credentialGuidance:
          'Send Authorization: Bearer ${HODEI_TOKEN} in the request header over HTTPS.',
        readOnly,
        steps: [
          readOnly
            ? {
                title: `Download artifact (${mode}, read-only)`,
                command: `curl -fsSL -H "Authorization: Bearer \${HODEI_TOKEN}" "${endpointUrl}/<path>" -o <file>`,
              }
            : {
                title: 'Upload and download artifact (hosted)',
                command: [
                  `curl -fsSL -X PUT -H "Authorization: Bearer \${HODEI_TOKEN}" --data-binary @<file> "${endpointUrl}/<path>"`,
                  `curl -fsSL -H "Authorization: Bearer \${HODEI_TOKEN}" "${endpointUrl}/<path>" -o <file>`,
                ].join('\n'),
              },
        ],
      };
    }

    case 'cargo': {
      const endpointUrl = `sparse+${baseUrl}/cargo/${repo}/`;
      return {
        format,
        mode,
        clientLabel: 'cargo',
        clientVersion: '1.80+',
        verificationStatus: verificationStatusOf(cell),
        dialect: cell?.dialect,
        endpointUrl,
        credentialGuidance:
          'Store your token in $CARGO_HOME/credentials.toml (mode 600) or CARGO_REGISTRIES_HODEI_TOKEN.',
        readOnly,
        steps: [
          {
            title: 'Configure .cargo/config.toml',
            command: `[registries.hodei]\nindex = "${endpointUrl}"`,
          },
          {
            title: readOnly
              ? `Search crates (${mode})`
              : 'Publish crate (hosted)',
            command: readOnly
              ? 'cargo search --registry hodei <crate>'
              : 'cargo publish --registry hodei',
          },
        ],
      };
    }

    case 'nuget': {
      const endpointUrl = `${baseUrl}/nuget/${repo}/v3/index.json`;
      return {
        format,
        mode,
        clientLabel: '.NET SDK',
        clientVersion: '8.0+',
        verificationStatus: verificationStatusOf(cell),
        dialect: cell?.dialect,
        endpointUrl,
        credentialGuidance:
          'Pass --api-key "${HODEI_TOKEN}" via environment variable or keep credentials out of versioned nuget.config.',
        readOnly,
        steps: [
          {
            title: 'Register NuGet v3 source',
            command: `dotnet nuget add source "${endpointUrl}" --name "hodei-${repo}"`,
          },
          {
            title: readOnly
              ? `Restore packages (${mode})`
              : 'Push package (hosted)',
            command: readOnly
              ? `dotnet restore --source "hodei-${repo}"`
              : `dotnet nuget push <package>.nupkg --source "hodei-${repo}" --api-key "\${HODEI_TOKEN}"`,
          },
        ],
      };
    }

    case 'go': {
      const endpointUrl = `${baseUrl}/go/${repo}`;
      return {
        format,
        mode,
        clientLabel: 'go',
        clientVersion: '1.22+',
        verificationStatus: verificationStatusOf(cell),
        dialect: cell?.dialect,
        endpointUrl,
        credentialGuidance: `Configure ~/.netrc (mode 600) for ${authority} over HTTPS.`,
        readOnly,
        steps: [
          {
            title: `Fetch module via GOPROXY (${mode})`,
            command: `GOPROXY="${endpointUrl}" go get <module>@<version>`,
          },
        ],
      };
    }

    case 'apt': {
      const endpointUrl = `${baseUrl}/apt/${repo}`;
      return {
        format,
        mode,
        clientLabel: 'apt',
        clientVersion: '2.7+',
        verificationStatus: verificationStatusOf(cell),
        dialect: cell?.dialect,
        endpointUrl,
        credentialGuidance: `Install the public key from ${endpointUrl}/key.asc with signed-by and store credentials in /etc/apt/auth.conf.d/ (mode 600).`,
        readOnly,
        steps: [
          {
            title: 'Install repository signing key',
            command: `curl -fsSL "${endpointUrl}/key.asc" | sudo tee /etc/apt/keyrings/hodei-${repo}.asc > /dev/null`,
          },
        ],
      };
    }

    case 'rpm': {
      const endpointUrl = `${baseUrl}/yum/${repo}`;
      return {
        format,
        mode,
        clientLabel: 'dnf / rpm',
        clientVersion: '4.14+ / 4.18+',
        verificationStatus: verificationStatusOf(cell),
        dialect: cell?.dialect,
        endpointUrl,
        credentialGuidance: `Keep gpgcheck=1 and repo_gpgcheck=1 with gpgkey=${endpointUrl}/key.asc.`,
        readOnly,
        steps: [
          {
            title: 'Configure DNF repository',
            command: `sudo dnf config-manager --add-repo "${endpointUrl}/"`,
          },
        ],
      };
    }

    case 'helm': {
      // The dialect decides the surface: the classic chart index
      // (`helm repo add` against /helm/{repo}/) and the OCI surface
      // (`helm pull oci://...` against /v2/{repo}/...) are different
      // protocols on different URLs, and a recipe for one must never
      // speak the other. The `helm` format itself is the classic one;
      // charts ride OCI either as the `oci` format or, when the cell
      // declares the OCI dialect, through this same case. A non-empty
      // dialect outside the known helm set generates nothing: falling
      // through to the classic commands would copy a protocol the
      // cell does not speak.
      if (!isKnownHelmDialect(cell?.dialect)) {
        throw new Error(
          `No native client recipe is available for ${format} with dialect ${cell?.dialect}`
        );
      }
      if (cell?.dialect === 'oci-distribution') {
        const endpointUrl = `${baseUrl}/v2/${repo}`;
        return {
          format,
          mode,
          clientLabel: 'helm',
          clientVersion: '3.14+',
          verificationStatus: verificationStatusOf(cell),
          dialect: cell.dialect,
          endpointUrl,
          credentialGuidance: `Helm charts are served on the OCI surface (/v2/{repo}/...). Authenticate with helm registry login ${authority} over HTTPS.`,
          readOnly,
          steps: [
            {
              title: 'Authenticate and pull OCI chart',
              command: [
                `helm registry login ${authority}`,
                `helm pull oci://${authority}/${repo}/<chart> --version <version>`,
              ].join('\n'),
            },
          ],
        };
      }
      const endpointUrl = `${baseUrl}/helm/${repo}`;
      return {
        format,
        mode,
        clientLabel: 'helm',
        clientVersion: '3.14+',
        verificationStatus: verificationStatusOf(cell),
        // Legacy cells carry no dialect; the commands below are the
        // classic protocol, so the badge names exactly that.
        dialect: 'helm-classic-index',
        endpointUrl,
        credentialGuidance: `Helm charts are served from the classic chart index at /helm/{repo}/. Authenticate over HTTPS with your account as the username and your token as the password; never place the token in a URL.`,
        readOnly,
        steps: [
          ...(readOnly
            ? []
            : [
                {
                  title: 'Publish chart (hosted)',
                  command: `curl -fsSL -u "$HODEI_USER:\${HODEI_TOKEN}" -X PUT --data-binary @<chart>-<version>.tgz "${endpointUrl}/charts/<chart>-<version>.tgz"`,
                },
              ]),
          {
            title: 'Add the chart repository and pull a chart',
            command: [
              `helm repo add hodei ${endpointUrl}/`,
              'helm repo update hodei',
              'helm pull hodei/<chart> --version <version>',
            ].join('\n'),
          },
        ],
      };
    }

    default:
      throw new Error(`No native client recipe is available for ${format}`);
  }
};
