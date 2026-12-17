/**
 * The command palette: every page, action, repository and artifact
 * of the console, found by typing, from any authenticated screen.
 *
 * The palette is additive. It is mounted by the authenticated
 * layout beside the ordinary navigation, which keeps working
 * exactly as it did without it; the only key it ever intercepts
 * is the declared Ctrl-K / Cmd-K shortcut (from anywhere,
 * including from an input — that is the shortcut's job), and it
 * intercepts nothing while closed beyond opening on that
 * shortcut. Ordinary typing, and every other browser shortcut,
 * pass untouched.
 *
 * Pages and actions are read from the single action registry
 * (`../lib/actionRegistry`): the palette holds no title, route or
 * requirement of its own. Repositories come from the catalog list
 * the Repositories screen already reads, and artifacts from the
 * same search the Artifacts screen sends, so a result here is a
 * result there, reached without leaving the current screen until
 * the person chooses to open it.
 *
 * Permission is honest, in both directions. An entry whose
 * declared requirement the current signals do not satisfy is
 * shown blocked — lock and reason — and Enter or click does not
 * execute it. An entry the palette allows is allowed by the same
 * signal that gates the screen (`resolveActionAvailability`):
 * the administrative probe, the deployment declaration, or, where
 * the screen itself lets the service decide each operation in
 * place, a navigation to that screen with the limit declared.
 * The palette never claims a permission no screen has.
 *
 * Focus and dialog behaviour are the ones of the house modal
 * system (Radix): while open, focus is trapped inside; Escape
 * closes; and closing returns focus to the element that had it
 * when the palette shortcut was pressed (on close auto-focus,
 * so every close path returns it; when that element is gone, the
 * main landmark receives it instead of the body). The input
 * carries the combobox role
 * with `aria-activedescendant` over the listbox options, so the
 * arrow keys move the active option without moving DOM focus,
 * and every option has an accessible name that includes its
 * group, its requirement and, when blocked, the reason.
 */

import { Fragment, useEffect, useMemo, useRef, useState } from 'react';
import { useNavigate } from 'react-router-dom';
import { Lock, Search } from 'lucide-react';

import { Modal, ModalContent, ModalTitle } from '@/components/ui/Modal';
import { useAuthStore } from '@/shared/stores/auth.store';

import {
  useDeploymentFeature,
  useRepositories,
  useSearch,
} from '../hooks/useConsole';
import {
  filterActions,
  requirementLabel,
  resolveActionAvailability,
  routeOf,
  textMatchesQuery,
  type ActionAvailabilitySignals,
} from '../lib/actionRegistry';
import { buildPackageDetailPath } from '../lib/packageReference';

/** How many artifacts the palette asks the search for. */
const ARTIFACT_RESULT_LIMIT = 8;

/** How many repositories the palette lists for one query. */
const REPOSITORY_RESULT_LIMIT = 6;

/** The search text needs this many characters, as the browser requires. */
const MIN_ARTIFACT_TEXT_LENGTH = 3;

const LISTBOX_ID = 'command-palette-listbox';
const INPUT_ID = 'command-palette-input';

interface PaletteItem {
  /** Unique across groups: the registry id, or a dynamic result id. */
  id: string;
  group: 'Pages' | 'Actions' | 'Repositories' | 'Artifacts';
  title: string;
  subtitle: string;
  /** The declared requirement, as a person reads it. */
  requirement: string;
  to?: string;
  blockedReason?: string;
}

const optionIdOf = (item: PaletteItem): string =>
  `command-palette-option-${item.id.replace(/[^a-zA-Z0-9_-]+/g, '-')}`;

const accessibleNameOf = (item: PaletteItem): string => {
  const parts = [item.title, item.group, item.subtitle, item.requirement];
  if (item.blockedReason) {
    parts.push('Blocked', item.blockedReason);
  }
  return parts.filter(Boolean).join('. ');
};

export const CommandPalette = () => {
  const navigate = useNavigate();
  const administrativeCapability = useAuthStore(
    state => state.administrativeCapability
  );
  const probeAdministrativeCapability = useAuthStore(
    state => state.probeAdministrativeCapability
  );
  const tokenAvailability = useDeploymentFeature('tokenManagement');
  const profileAvailability = useDeploymentFeature('profileManagement');
  const userAvailability = useDeploymentFeature('userManagement');
  const investigationsAvailability = useDeploymentFeature('investigations');
  const trustedPublishersAvailability =
    useDeploymentFeature('trustedPublishers');

  const [open, setOpen] = useState(false);
  const [query, setQuery] = useState('');
  const [activeIndex, setActiveIndex] = useState(0);
  const inputRef = useRef<HTMLInputElement>(null);
  const previousFocusRef = useRef<HTMLElement | null>(null);

  const trimmedQuery = query.trim();
  // Closed, the palette asks for nothing the current screen has
  // not asked: repositories are read only while it is open.
  const repositories = useRepositories(open);
  const artifactSearch = useSearch(
    { text: trimmedQuery, limit: ARTIFACT_RESULT_LIMIT },
    open && trimmedQuery.length >= MIN_ARTIFACT_TEXT_LENGTH
  );

  const signals: ActionAvailabilitySignals = useMemo(
    () => ({
      administrativeCapability,
      deploymentFeatures: {
        tokenManagement: tokenAvailability,
        profileManagement: profileAvailability,
        userManagement: userAvailability,
        investigations: investigationsAvailability,
        trustedPublishers: trustedPublishersAvailability,
      },
    }),
    [
      administrativeCapability,
      tokenAvailability,
      profileAvailability,
      userAvailability,
      investigationsAvailability,
      trustedPublishersAvailability,
    ]
  );

  const items = useMemo<PaletteItem[]>(() => {
    const registryItems: PaletteItem[] = filterActions(query).map(action => {
      const availability = resolveActionAvailability(action, signals);
      return {
        id: action.id,
        group: action.kind === 'page' ? 'Pages' : 'Actions',
        title: action.title,
        subtitle: action.description,
        requirement: requirementLabel(action.requirement),
        to: routeOf(action),
        blockedReason:
          availability.state === 'blocked' ? availability.reason : undefined,
      };
    });

    const repositoryItems: PaletteItem[] = [];
    if (trimmedQuery.length > 0) {
      for (const repository of repositories.data?.repositories ?? []) {
        if (repositoryItems.length >= REPOSITORY_RESULT_LIMIT) break;
        if (
          !textMatchesQuery(
            [repository.name, repository.format, repository.mode],
            trimmedQuery
          )
        ) {
          continue;
        }
        repositoryItems.push({
          id: `repository:${repository.name}`,
          group: 'Repositories',
          title: repository.name,
          subtitle: `${repository.format} · ${repository.mode}`,
          requirement: 'Available when signed in',
          // The known repository travels with the destination: the
          // browser opens scoped to it, as a repository result should.
          to: `/console/browse?repository=${encodeURIComponent(repository.name)}`,
        });
      }
    }

    const artifactItems: PaletteItem[] = (
      artifactSearch.data?.results ?? []
    ).map(hit => ({
      id: `artifact:${hit.repository}/${hit.asset_path}`,
      group: 'Artifacts' as const,
      title: hit.package_name || hit.asset_path,
      subtitle: `${hit.repository} · ${hit.asset_path}`,
      requirement: 'Available when signed in',
      to: buildPackageDetailPath(hit.repository, hit.asset_path),
    }));

    return [...registryItems, ...repositoryItems, ...artifactItems];
  }, [query, signals, repositories.data, trimmedQuery, artifactSearch.data]);

  const clampedActiveIndex =
    items.length === 0 ? 0 : Math.min(activeIndex, items.length - 1);
  const activeItem = items[clampedActiveIndex];

  // Ask once per opening whether the administrative surface admits
  // this principal when it has not been asked yet: the palette
  // reads the same verdict the gates read, and a verdict nobody
  // requested cannot be replaced by a guess.
  useEffect(() => {
    if (!open) return;
    if (administrativeCapability !== 'unknown') return;
    void probeAdministrativeCapability();
  }, [open, administrativeCapability, probeAdministrativeCapability]);

  // A new query starts from the first result.
  useEffect(() => {
    setActiveIndex(0);
  }, [query]);

  const closePalette = () => {
    setOpen(false);
    setQuery('');
    setActiveIndex(0);
  };

  const executeItem = (item: PaletteItem | undefined) => {
    if (!item || item.blockedReason || !item.to) {
      return;
    }
    const to = item.to;
    closePalette();
    void navigate(to);
  };

  // The one declared shortcut: Ctrl-K, and Cmd-K (metaKey) so
  // the same press opens it on macOS. Either modifier alone
  // suffices and both together still open it once; the client
  // does not distinguish platforms. While closed it is
  // intercepted from anywhere — from an input too, which is
  // where a person typing a name will press it, exactly as
  // Ctrl-K already behaved. Every other key, including plain
  // typing in any field, is left alone.
  useEffect(() => {
    if (open) return;
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.altKey || event.repeat) return;
      if (!event.ctrlKey && !event.metaKey) return;
      if (event.key.toLowerCase() !== 'k') return;
      // Another modal owns the screen (a confirmation, a form):
      // the palette does not open on top of it, and the shortcut
      // is left untouched instead of intercepted.
      if (document.querySelector('dialog[open], [role="dialog"]')) return;
      event.preventDefault();
      previousFocusRef.current =
        document.activeElement instanceof HTMLElement &&
        document.activeElement !== document.body
          ? document.activeElement
          : null;
      setQuery('');
      setActiveIndex(0);
      setOpen(true);
    };
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  }, [open]);

  const onInputKeyDown = (event: React.KeyboardEvent<HTMLInputElement>) => {
    if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
      event.preventDefault();
      if (items.length === 0) return;
      const delta = event.key === 'ArrowDown' ? 1 : -1;
      setActiveIndex(
        (clampedActiveIndex + delta + items.length) % items.length
      );
    } else if (event.key === 'Home') {
      event.preventDefault();
      setActiveIndex(0);
    } else if (event.key === 'End') {
      event.preventDefault();
      if (items.length > 0) setActiveIndex(items.length - 1);
    } else if (event.key === 'Enter') {
      event.preventDefault();
      executeItem(activeItem);
    }
    // Escape is the dialog's own: Radix closes on it and focus
    // returns through the modal system, not a parallel handler.
  };

  let lastGroup: PaletteItem['group'] | undefined;

  return (
    <Modal
      open={open}
      onOpenChange={(nextOpen: boolean) => {
        if (nextOpen) {
          setOpen(true);
        } else {
          closePalette();
        }
      }}
    >
      <ModalContent
        onOpenAutoFocus={event => {
          event.preventDefault();
          inputRef.current?.focus();
        }}
        onCloseAutoFocus={event => {
          // Focus return runs as the content unmounts, so it
          // covers every close path — Escape, outside click,
          // the Close button, and item activation (which closes
          // by state, without Radix asking). Focusing the
          // invoker here survives the unmount; a microtask
          // scheduled at close initiation would still see focus
          // inside the exiting dialog and give up. When the
          // invoker is gone (unmounted, or the navigation it
          // triggered replaced its screen), focus falls to the
          // main landmark instead of being lost to the body.
          const opener = previousFocusRef.current;
          const target =
            opener?.isConnected === true
              ? opener
              : document.getElementById('main-content');
          if (!target) return;
          event.preventDefault();
          target.focus({ preventScroll: true });
        }}
        aria-describedby={undefined}
        className="max-h-[80dvh] max-w-xl gap-0 overflow-hidden p-0"
      >
        <ModalTitle className="sr-only">Command palette</ModalTitle>
        <div className="flex items-center gap-2 border-b border-[var(--hodei-border)] px-4">
          <Search
            className="h-4 w-4 shrink-0 text-[var(--hodei-text-muted)]"
            aria-hidden="true"
          />
          <label htmlFor={INPUT_ID} className="sr-only">
            Search pages, actions, repositories and artifacts
          </label>
          <input
            ref={inputRef}
            id={INPUT_ID}
            type="text"
            role="combobox"
            aria-expanded={open}
            aria-controls={LISTBOX_ID}
            aria-activedescendant={
              activeItem ? optionIdOf(activeItem) : undefined
            }
            aria-autocomplete="list"
            autoComplete="off"
            spellCheck={false}
            value={query}
            onChange={event => setQuery(event.target.value)}
            onKeyDown={onInputKeyDown}
            placeholder="Search pages, actions, repositories, artifacts…"
            className="h-12 w-full bg-transparent pr-10 text-sm text-[var(--hodei-text)] focus:outline-none focus:ring-2 focus:ring-inset focus:ring-[var(--hodei-focus-ring)] placeholder:text-[var(--hodei-text-muted)]"
          />
        </div>

        <div className="overflow-y-auto">
          {items.length > 0 ? (
            <ul
              id={LISTBOX_ID}
              role="listbox"
              aria-label="Command results"
              className="py-2"
            >
              {items.map((item, index) => {
                const showGroupHeader = item.group !== lastGroup;
                lastGroup = item.group;
                const blocked = item.blockedReason !== undefined;
                return (
                  <Fragment key={item.id}>
                    {showGroupHeader && (
                      <li
                        role="presentation"
                        aria-hidden="true"
                        className="px-4 pb-1 pt-2 text-xs font-semibold uppercase tracking-wide text-[var(--hodei-text-muted)]"
                      >
                        {item.group}
                      </li>
                    )}
                    <li
                      id={optionIdOf(item)}
                      role="option"
                      aria-selected={index === clampedActiveIndex}
                      aria-disabled={blocked || undefined}
                      aria-label={accessibleNameOf(item)}
                      data-testid={`command-palette-option-${item.id}`}
                      onMouseEnter={() => setActiveIndex(index)}
                      onClick={() => executeItem(item)}
                      className={[
                        'flex cursor-pointer items-start gap-2 px-4 py-2',
                        index === clampedActiveIndex
                          ? 'bg-[var(--hodei-surface-muted)]'
                          : '',
                        blocked ? 'opacity-70' : '',
                      ].join(' ')}
                    >
                      {blocked && (
                        <Lock
                          className="mt-0.5 h-4 w-4 shrink-0 text-[var(--hodei-text-muted)]"
                          aria-hidden="true"
                        />
                      )}
                      <span className="min-w-0">
                        <span className="block truncate text-sm font-medium text-[var(--hodei-text)]">
                          {item.title}
                        </span>
                        <span className="block truncate text-xs text-[var(--hodei-text-muted)]">
                          {item.subtitle}
                        </span>
                        <span className="block text-xs text-[var(--hodei-text-muted)]">
                          {blocked ? item.blockedReason : item.requirement}
                        </span>
                      </span>
                    </li>
                  </Fragment>
                );
              })}
            </ul>
          ) : (
            <p
              role="status"
              className="px-4 py-6 text-sm text-[var(--hodei-text-muted)]"
            >
              {trimmedQuery
                ? `No results for “${trimmedQuery}”.`
                : 'No pages or actions to show.'}
            </p>
          )}

          {artifactSearch.isFetching && (
            <p
              role="status"
              className="px-4 pb-2 text-xs text-[var(--hodei-text-muted)]"
            >
              Searching artifacts…
            </p>
          )}
          {artifactSearch.error && (
            <p
              role="status"
              className="px-4 pb-2 text-xs text-[var(--hodei-text-muted)]"
            >
              Artifact search could not be loaded. Pages, actions and
              repositories are still listed.
            </p>
          )}
        </div>

        <p className="border-t border-[var(--hodei-border)] px-4 py-2 text-xs text-[var(--hodei-text-muted)]">
          ↑↓ to move · Enter to open · Esc to close
        </p>
      </ModalContent>
    </Modal>
  );
};
