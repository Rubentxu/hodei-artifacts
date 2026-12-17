import { useCallback, useEffect, useState, type FormEvent } from 'react';
import { Card } from '@/components/ui/Card';
import { PageHeader } from '@/components/layout/PageHeader';
import {
  iamPolicyService,
  type IamPolicySummary,
} from '@/features/policies/services/policyApi';

const messageOf = (error: unknown) =>
  typeof error === 'object' && error !== null && 'message' in error
    ? String(error.message)
    : 'The service could not complete the request.';

// The shared client rejects a refusal as a typed error carrying its HTTP
// status, so a 403 on the load is the service's own decision about this
// principal: not a guess of ours, and not a role invented in the browser.
const isDenied = (error: unknown) =>
  typeof error === 'object' &&
  error !== null &&
  'status' in error &&
  (error as { status?: unknown }).status === 403;

const PoliciesPage = () => {
  const [policies, setPolicies] = useState<IamPolicySummary[]>([]);
  const [id, setId] = useState('');
  const [hrn, setHrn] = useState('');
  const [content, setContent] = useState('');
  const [description, setDescription] = useState('');
  const [principals, setPrincipals] = useState('');
  const [notice, setNotice] = useState('');
  const [error, setError] = useState('');
  const [busy, setBusy] = useState(false);
  // No operation is offered until a load has settled, and none is offered
  // after the service has refused this principal with a 403: a form that
  // can only fail is not a form. A failure that is not a refusal (nothing
  // answered, or a 500) proves nothing about permission, so it keeps the
  // behaviour the page had before. Assumption: inferring "no permission
  // to create" from a list 403 is a coarse model versus the gate's
  // per-method/resource permissions; adopted by task definition.
  const [loaded, setLoaded] = useState(false);
  const [denied, setDenied] = useState(false);

  const refresh = useCallback(async () => {
    setPolicies(await iamPolicyService.list());
  }, []);
  useEffect(() => {
    void refresh()
      .then(() => setDenied(false))
      .catch(e => {
        if (isDenied(e)) {
          setDenied(true);
        }
        setError(messageOf(e));
      })
      .finally(() => setLoaded(true));
  }, [refresh]);
  const run = async (operation: () => Promise<void>) => {
    setBusy(true);
    setError('');
    setNotice('');
    try {
      await operation();
    } catch (e) {
      setError(messageOf(e));
    } finally {
      setBusy(false);
    }
  };
  const select = (policyHrn: string) =>
    void run(async () => {
      const policy = await iamPolicyService.get(policyHrn);
      setHrn(policy.hrn);
      setContent(policy.content);
      setDescription(policy.description ?? '');
      setPrincipals(policy.attached_principals.join('\n'));
    });
  const save = (event: FormEvent) => {
    event.preventDefault();
    void run(async () => {
      if (hrn) await iamPolicyService.update(hrn, content, description);
      else
        await iamPolicyService.create(
          id,
          content,
          description,
          principals
            .split('\n')
            .map(s => s.trim())
            .filter(Boolean)
        );
      setNotice(hrn ? 'IAM policy updated.' : 'IAM policy created.');
      setHrn('');
      setId('');
      setContent('');
      setDescription('');
      setPrincipals('');
      try {
        await refresh();
      } catch (e) {
        setError(`Saved, but the list could not be refreshed: ${messageOf(e)}`);
      }
    });
  };
  const remove = (policyHrn: string) =>
    void run(async () => {
      await iamPolicyService.delete(policyHrn);
      setNotice('IAM policy deleted.');
      if (hrn === policyHrn) {
        setHrn('');
        setContent('');
        setDescription('');
        setPrincipals('');
      }
      try {
        await refresh();
      } catch (e) {
        setError(
          `Deleted, but the list could not be refreshed: ${messageOf(e)}`
        );
      }
    });
  return (
    <div data-testid="access-policies-page">
      <PageHeader
        title="Access Policies"
        subtitle="Manage IAM Cedar access control policies, separate from trust policies"
      />
      <Card className="p-6">
        {error && <p role="alert">{error}</p>}
        {notice && <p role="status">{notice}</p>}
        <h2>IAM policies</h2>
        <ul data-testid="access-policies-list">
          {policies.map((policy, index) => (
            <li key={policy.hrn} data-testid={`access-policy-item-${index}`}>
              <span>
                {policy.name} — {policy.hrn}
              </span>{' '}
              <button
                type="button"
                disabled={busy}
                onClick={() => select(policy.hrn)}
                data-testid={`access-policy-edit-${index}`}
              >
                Edit
              </button>{' '}
              <button
                type="button"
                disabled={busy}
                onClick={() => remove(policy.hrn)}
                data-testid={`access-policy-delete-${index}`}
              >
                Delete
              </button>
            </li>
          ))}
        </ul>
        {denied ? (
          <p>
            You do not have permission to manage IAM policies, so the policy
            form is not available.
          </p>
        ) : loaded ? (
          <form onSubmit={save} data-testid="access-policy-form">
            <h3>{hrn ? `Edit ${hrn}` : 'Create IAM policy'}</h3>
            {!hrn && (
              <label>
                Policy ID{' '}
                <input
                  required
                  value={id}
                  onChange={e => setId(e.target.value)}
                  data-testid="access-policy-id-input"
                />
              </label>
            )}
            <label>
              Cedar content{' '}
              <textarea
                required
                value={content}
                onChange={e => setContent(e.target.value)}
                data-testid="access-policy-content-input"
              />
            </label>
            <label>
              Description{' '}
              <input
                value={description}
                onChange={e => setDescription(e.target.value)}
                data-testid="access-policy-description-input"
              />
            </label>
            {!hrn && (
              <label>
                Attached principal HRNs, one per line{' '}
                <textarea
                  value={principals}
                  onChange={e => setPrincipals(e.target.value)}
                  data-testid="access-policy-principals-input"
                />
              </label>
            )}
            {!hrn && (
              <p>A policy without attached principals does not grant access.</p>
            )}
            {hrn && (
              <p>
                Attached principals: {principals || 'None'}. The update contract
                does not change attachments.
              </p>
            )}
            <button
              disabled={busy}
              type="submit"
              data-testid="access-policy-submit"
            >
              {hrn ? 'Update' : 'Create'}
            </button>{' '}
            {hrn && (
              <button
                type="button"
                data-testid="access-policy-cancel"
                onClick={() => {
                  setHrn('');
                  setContent('');
                  setDescription('');
                  setPrincipals('');
                }}
              >
                Cancel
              </button>
            )}
          </form>
        ) : null}
      </Card>
    </div>
  );
};
export default PoliciesPage;
