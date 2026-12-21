/**
 * The repositories of the catalog.
 *
 * The list is the one the API returns for the account of the verified
 * principal: the repositories that principal may read, and not one more.
 * A repository of another account is not in the list and its name is
 * never guessed, because saying that it exists is saying that it belongs
 * to somebody.
 *
 * The format, the modality and the channel are shown next to the name,
 * because they are what decides how the repository behaves and what it
 * serves.
 *
 * Next to the repositories, the capability explorer shows the complete
 * coverage matrix the deployment reports. Both sections are tabs of the
 * same view, each announced with its role so the switch is legible
 * without seeing the page.
 */

import { useState } from 'react';
import { Link } from 'react-router-dom';
import { Package, Plus, Server, Terminal } from 'lucide-react';

import { Badge } from '@/components/ui/Badge';
import { Button } from '@/components/ui/Button';
import { Card, CardContent } from '@/components/ui/Card';
import { Spinner } from '@/components/ui/Spinner';

import { failureOf } from '../api/errors';
import type {
  RepositoryMode,
  RepositorySummary,
  ServeChannel,
} from '../api/types';
import { hasClientRecipe, isRepositoryMode } from '../clientConnect/recipes';
import { useRepositories } from '../hooks/useConsole';
import { CapabilityExplorer } from './CapabilityExplorer';
import { ClientConnectDialog } from './ClientConnectDialog';
import { FailureNotice } from './FailureNotice';
import { formatLabel } from './formatLabels';
import { RepositoryCreateDialog } from './RepositoryCreateDialog';
import { RepositoryManageSection } from './RepositoryManageSection';

/** The sections of the view, and the tab each one answers to. */
type ConsoleSection = 'repositories' | 'capabilities';

const SECTION_TABS: Array<{ id: ConsoleSection; label: string }> = [
  { id: 'repositories', label: 'Repositories' },
  { id: 'capabilities', label: 'Capability explorer' },
];

/** The label of a modality, as the console names it. */
const MODE_LABELS: Record<RepositoryMode, string> = {
  hosted: 'Hosted',
  proxy: 'Proxy',
  group: 'Group',
};

/** Narrows only the two known channel literals; inherited object keys are not channels. */
const isServeChannel = (channel: string): channel is ServeChannel =>
  channel === 'open' || channel === 'trusted';

/** The label of a channel, as the console names it. */
const CHANNEL_LABELS: Record<ServeChannel, string> = {
  open: 'Open',
  trusted: 'Trusted',
};

/** The badge of the channel. */
const CHANNEL_VARIANT: Record<ServeChannel, 'info' | 'success'> = {
  open: 'info',
  trusted: 'success',
};

export const RepositoriesView = () => {
  const [section, setSection] = useState<ConsoleSection>('repositories');

  return (
    <div className="flex flex-col gap-6">
      <div
        role="tablist"
        aria-label="Repository console sections"
        data-testid="repositories-tablist"
        className="flex gap-1 border-b border-[var(--hodei-border)]"
        onKeyDown={event => {
          const currentIndex = SECTION_TABS.findIndex(
            tab => tab.id === section
          );
          const nextIndex =
            event.key === 'ArrowRight'
              ? (currentIndex + 1) % SECTION_TABS.length
              : event.key === 'ArrowLeft'
                ? (currentIndex - 1 + SECTION_TABS.length) % SECTION_TABS.length
                : event.key === 'Home'
                  ? 0
                  : event.key === 'End'
                    ? SECTION_TABS.length - 1
                    : -1;
          if (nextIndex >= 0) {
            event.preventDefault();
            const nextTab = SECTION_TABS[nextIndex];
            setSection(nextTab.id);
            document.getElementById(`console-tab-${nextTab.id}`)?.focus();
          }
        }}
      >
        {SECTION_TABS.map(tab => (
          <button
            key={tab.id}
            type="button"
            role="tab"
            id={`console-tab-${tab.id}`}
            data-testid={`repositories-tab-${tab.id}`}
            aria-selected={section === tab.id}
            tabIndex={section === tab.id ? 0 : -1}
            aria-controls={`console-panel-${tab.id}`}
            onClick={() => setSection(tab.id)}
            className={`-mb-px rounded-t-md border border-b-0 px-4 py-2 text-sm font-medium transition-colors ${
              section === tab.id
                ? 'border-[var(--hodei-border)] bg-[var(--hodei-surface)] text-[var(--hodei-link)]'
                : 'border-transparent text-[var(--hodei-text-muted)] hover:text-[var(--hodei-text)]'
            }`}
          >
            {tab.label}
          </button>
        ))}
      </div>

      {section === 'repositories' ? (
        <div
          role="tabpanel"
          id="console-panel-repositories"
          aria-labelledby="console-tab-repositories"
          data-testid="repositories-panel-repositories"
        >
          <RepositoriesPanel />
        </div>
      ) : (
        <div
          role="tabpanel"
          id="console-panel-capabilities"
          aria-labelledby="console-tab-capabilities"
          data-testid="repositories-panel-capabilities"
        >
          <CapabilityExplorer />
        </div>
      )}
    </div>
  );
};

/** The repositories of the account, with the creation and the connection. */
const RepositoriesPanel = () => {
  const repositories = useRepositories();
  const [creating, setCreating] = useState(false);
  const [selectedForConnect, setSelectedForConnect] =
    useState<RepositorySummary | null>(null);

  if (repositories.isLoading) {
    return (
      <div className="flex items-center justify-center p-8" role="status">
        <Spinner />
        <span className="ml-2 text-sm text-[var(--hodei-text-muted)]">
          Loading the repositories…
        </span>
      </div>
    );
  }

  if (repositories.error) {
    return (
      <FailureNotice
        failure={failureOf(repositories.error)}
        headingLevel={2}
        operation="Loading repositories"
      />
    );
  }

  const list = repositories.data?.repositories ?? [];

  return (
    <div className="flex flex-col gap-6">
      <div className="flex justify-end">
        <Button
          onClick={() => setCreating(true)}
          leftIcon={<Plus />}
          data-testid="repository-create-button"
        >
          New repository
        </Button>
      </div>

      {list.length === 0 ? (
        <Card data-testid="repository-list-empty">
          <CardContent className="flex flex-col items-center gap-2 py-10 text-center">
            <Server
              className="h-8 w-8 text-[var(--hodei-text-faint)]"
              aria-hidden="true"
            />
            <p className="text-sm font-medium text-[var(--hodei-text)]">
              There is no repository you may read
            </p>
            <p className="text-sm text-[var(--hodei-text-muted)]">
              A repository that is not yours does not come here. Create one, or
              ask for the permission to read the ones that already exist.
            </p>
          </CardContent>
        </Card>
      ) : (
        <ul
          className="grid gap-4 md:grid-cols-2 xl:grid-cols-3"
          data-testid="repository-list"
        >
          {list.map(repository => (
            <RepositoryCard
              key={repository.name}
              repository={repository}
              onConnect={() => setSelectedForConnect(repository)}
            />
          ))}
        </ul>
      )}

      <RepositoryCreateDialog
        open={creating}
        onClose={() => setCreating(false)}
      />
      <ClientConnectDialog
        repository={selectedForConnect}
        onClose={() => setSelectedForConnect(null)}
      />
    </div>
  );
};

interface RepositoryCardProps {
  repository: RepositorySummary;
  onConnect: () => void;
}

const RepositoryCard = ({ repository, onConnect }: RepositoryCardProps) => (
  <li data-testid="repository-card">
    <Card className="h-full">
      <CardContent className="flex flex-col gap-3">
        <div className="flex items-start justify-between gap-2">
          <Link
            to={`/console/browse?repository=${encodeURIComponent(repository.name)}`}
            data-testid="repository-browse-link"
            aria-label={`Browse artifacts in ${repository.name}`}
            className="flex items-center gap-2 text-base font-semibold text-[var(--hodei-text)] hover:text-[var(--hodei-link)]"
          >
            <Package
              className="h-4 w-4 text-[var(--hodei-text-muted)]"
              aria-hidden="true"
            />
            {repository.name}
          </Link>
          <Badge
            variant={
              isServeChannel(repository.channel)
                ? CHANNEL_VARIANT[repository.channel]
                : 'secondary'
            }
          >
            {isServeChannel(repository.channel)
              ? CHANNEL_LABELS[repository.channel]
              : repository.channel}
          </Badge>
        </div>

        <dl className="flex flex-wrap gap-2 text-xs">
          <div className="rounded bg-[var(--hodei-surface-muted)] px-2 py-1">
            <dt className="inline text-[var(--hodei-text-muted)]">Format </dt>
            <dd className="inline font-medium text-[var(--hodei-text)]">
              {formatLabel(repository.format)}
            </dd>
          </div>
          <div className="rounded bg-[var(--hodei-surface-muted)] px-2 py-1">
            <dt className="inline text-[var(--hodei-text-muted)]">Modality </dt>
            <dd className="inline font-medium text-[var(--hodei-text)]">
              {isRepositoryMode(repository.mode)
                ? MODE_LABELS[repository.mode]
                : repository.mode}
            </dd>
          </div>
        </dl>

        <div className="mt-auto pt-1">
          {hasClientRecipe(repository.format, repository.mode) ? (
            <Button
              type="button"
              variant="outline"
              size="sm"
              leftIcon={<Terminal className="h-3.5 w-3.5" />}
              onClick={onConnect}
              aria-label={`Connect client to ${repository.name}`}
              data-testid="repository-connect-client"
            >
              Connect client
            </Button>
          ) : (
            <span className="text-xs text-[var(--hodei-text-muted)]">
              No client connection example for this format
            </span>
          )}
        </div>

        <RepositoryManageSection repository={repository} />
      </CardContent>
    </Card>
  </li>
);
