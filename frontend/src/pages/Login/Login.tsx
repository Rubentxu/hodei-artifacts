import { useState } from 'react';
import type { FormEvent } from 'react';
import { useHref, useLocation, useNavigate } from 'react-router-dom';
import { Card } from '@/components/ui/Card';
import { Input } from '@/components/ui/Input';
import { Button } from '@/components/ui/Button';
import { Spinner } from '@/components/ui/Spinner';
import {
  consumeReturnTo,
  peekReturnTo,
  useAuth,
} from '@/shared/stores/auth.store';
import {
  SessionRefusalError,
  theUserOf,
  verifyCredential,
} from '@/shared/api/session';
import { useNotifications } from '@/shared/stores/ui.store';

/**
 * What the console says when a credential does not open a session.
 *
 * The two failures are told apart on purpose: a credential the service
 * refused is the caller's problem, and a service that could not answer is
 * its own.
 */
const theMessageOf = (error: unknown): string => {
  if (error instanceof SessionRefusalError) {
    return error.reason === 'refused'
      ? 'The service did not accept this access token.'
      : 'The service cannot answer right now.';
  }
  return 'The sign in could not be completed.';
};

const Login = () => {
  const [token, setToken] = useState('');
  const [isLoading, setIsLoading] = useState(false);

  const { login } = useAuth();
  const { showError, showSuccess } = useNotifications();
  const navigate = useNavigate();
  const location = useLocation();
  // A fragment alone resolves against the build's base, not the current
  // document: the skip link follows the same rule as the main layout's.
  const mainContentHref = useHref({
    pathname: location.pathname,
    search: location.search,
    hash: '#main-content',
  });

  const fromLocation = location.state?.from as
    | { pathname?: string; search?: string; hash?: string }
    | undefined;
  // The navigation state carries the destination on the usual path; the
  // tab storage keeps it when that state did not survive (return-to).
  const candidate = fromLocation?.pathname
    ? `${fromLocation.pathname}${fromLocation.search ?? ''}${fromLocation.hash ?? ''}`
    : peekReturnTo();
  // The router also matches '/login/' and '/LOGIN' against this page,
  // so those spellings count as the sign-in page itself (HSP-513).
  const candidatePathname = candidate?.split(/[?#]/)[0].toLowerCase();
  const from =
    candidate &&
    candidate.startsWith('/') &&
    !candidate.startsWith('//') &&
    candidatePathname !== '/login' &&
    !candidatePathname?.startsWith('/login/')
      ? candidate
      : '/';

  const handleSubmit = async (e: FormEvent) => {
    e.preventDefault();
    const credential = token.trim();
    if (credential.length === 0) {
      showError('Sign in failed', 'Enter the access token of your account.');
      return;
    }
    setIsLoading(true);

    try {
      // The session opens only when the service says that the credential
      // is one it accepts: the browser never decides that on its own.
      const session = await verifyCredential(credential);

      login(theUserOf(session), credential);
      consumeReturnTo();
      showSuccess('Signed in', 'The service accepted your access token.');

      // Redirect to the intended page or home
      navigate(from, { replace: true });
    } catch (error: unknown) {
      showError('Sign in failed', theMessageOf(error));
    } finally {
      setIsLoading(false);
    }
  };

  return (
    <div className="flex min-h-screen flex-col bg-gray-50">
      <a
        href={mainContentHref}
        className="sr-only focus:not-sr-only focus:fixed focus:top-3 focus:left-3 focus:z-50 focus:rounded-md focus:bg-[var(--hodei-slate)] focus:px-4 focus:py-2 focus:text-sm focus:font-medium focus:text-white focus:outline-none focus:ring-2 focus:ring-[var(--hodei-focus-ring)]"
      >
        Skip to main content
      </a>
      <header className="border-b border-[var(--hodei-border)] bg-[var(--hodei-surface)]">
        <div className="container mx-auto px-4 py-3 sm:px-6">
          <div className="flex items-center gap-2">
            <span
              className="inline-flex h-7 w-7 items-center justify-center rounded-md bg-[var(--hodei-slate)] text-xs font-semibold text-white"
              aria-hidden="true"
            >
              HA
            </span>
            <span className="text-lg font-bold tracking-tight text-[var(--hodei-text)]">
              Hodei Artifacts
            </span>
          </div>
        </div>
      </header>
      <main
        id="main-content"
        tabIndex={-1}
        className="flex flex-1 items-center justify-center px-4 py-12 sm:px-6 lg:px-8 focus:outline-none"
      >
        <div className="w-full max-w-md space-y-8">
          <div className="text-center">
            <h1 className="mt-6 text-3xl font-extrabold text-gray-900">
              Sign in to Hodei Artifacts
            </h1>
            <p className="mt-2 text-sm text-gray-600">
              The service holds no password for you: paste the access token of
              your account and it will tell whether it accepts it
            </p>
            <p className="mt-4 text-sm text-gray-600">
              Where does the token come from? The administrator who operates
              this deployment issues the access token for your account. If you
              do not have one yet, ask that administrator for it: the console
              cannot create one for you.
            </p>
          </div>

          <Card className="px-8 py-6">
            <form
              className="space-y-6"
              onSubmit={handleSubmit}
              data-testid="login-form"
            >
              <Input
                id="access-token"
                data-testid="login-token-input"
                label="Access token"
                type="password"
                value={token}
                onChange={e => setToken(e.target.value)}
                placeholder="Paste your access token"
                required
                disabled={isLoading}
                autoComplete="off"
              />

              <Button
                type="submit"
                className="w-full relative"
                disabled={isLoading}
                data-testid="login-submit"
              >
                {isLoading ? (
                  <>
                    <Spinner size="sm" variant="white" className="mr-2" />
                    Signing in...
                  </>
                ) : (
                  'Sign in'
                )}
              </Button>
            </form>
          </Card>
        </div>
      </main>
    </div>
  );
};

export default Login;
