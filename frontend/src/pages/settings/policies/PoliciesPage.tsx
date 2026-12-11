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

  const refresh = useCallback(async () => {
    setPolicies(await iamPolicyService.list());
  }, []);
  useEffect(() => {
    void refresh().catch(e => setError(messageOf(e)));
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
    <div>
      <PageHeader
        title="IAM access policies"
        subtitle="Manage Cedar access control policies, separate from trust policies"
      />
      <Card className="p-6">
        {error && <p role="alert">{error}</p>}
        {notice && <p role="status">{notice}</p>}
        <h2>IAM policies</h2>
        <ul>
          {policies.map(policy => (
            <li key={policy.hrn}>
              <span>
                {policy.name} — {policy.hrn}
              </span>{' '}
              <button
                type="button"
                disabled={busy}
                onClick={() => select(policy.hrn)}
              >
                Edit
              </button>{' '}
              <button
                type="button"
                disabled={busy}
                onClick={() => remove(policy.hrn)}
              >
                Delete
              </button>
            </li>
          ))}
        </ul>
        <form onSubmit={save}>
          <h3>{hrn ? `Edit ${hrn}` : 'Create IAM policy'}</h3>
          {!hrn && (
            <label>
              Policy ID{' '}
              <input
                required
                value={id}
                onChange={e => setId(e.target.value)}
              />
            </label>
          )}
          <label>
            Cedar content{' '}
            <textarea
              required
              value={content}
              onChange={e => setContent(e.target.value)}
            />
          </label>
          <label>
            Description{' '}
            <input
              value={description}
              onChange={e => setDescription(e.target.value)}
            />
          </label>
          {!hrn && (
            <label>
              Attached principal HRNs, one per line{' '}
              <textarea
                value={principals}
                onChange={e => setPrincipals(e.target.value)}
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
          <button disabled={busy} type="submit">
            {hrn ? 'Update' : 'Create'}
          </button>{' '}
          {hrn && (
            <button
              type="button"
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
      </Card>
    </div>
  );
};
export default PoliciesPage;
