import { useState } from 'react';
import type { FormEvent } from 'react';
import { useNavigate, useLocation } from 'react-router-dom';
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
    <div className="min-h-screen bg-gray-50 flex items-center justify-center py-12 px-4 sm:px-6 lg:px-8">
      <div className="max-w-md w-full space-y-8">
        <div className="text-center">
          <h2 className="mt-6 text-3xl font-extrabold text-gray-900">
            Sign in to Hodei Artifacts
          </h2>
          <p className="mt-2 text-sm text-gray-600">
            The service holds no password for you: paste the access token of
            your account and it will tell whether it accepts it
          </p>
          <p className="mt-4 text-sm text-gray-600">
            Where does the token come from? The administrator who operates this
            deployment issues the access token for your account. If you do not
            have one yet, ask that administrator for it: the console cannot
            create one for you.
          </p>
        </div>

        <Card className="px-8 py-6">
          <form className="space-y-6" onSubmit={handleSubmit}>
            <Input
              id="access-token"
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
    </div>
  );
};

export default Login;
