import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { http, HttpResponse } from 'msw';
import { server } from '@/shared/test/mocks/server';
import PoliciesPage from './PoliciesPage';
import { iamPolicyService } from '@/features/policies/services/policyApi';

vi.mock('@/features/policies/services/policyApi', () => ({
  iamPolicyService: {
    list: vi.fn(),
    get: vi.fn(),
    create: vi.fn(),
    update: vi.fn(),
    delete: vi.fn(),
  },
}));

beforeEach(() => {
  vi.resetAllMocks();
  vi.mocked(iamPolicyService.list).mockResolvedValue([]);
});
describe('IAM policy route', () => {
  it('confirms creation only after the backend answers', async () => {
    let resolve!: (value: {
      hrn: string;
      content: string;
      description: null;
    }) => void;
    vi.mocked(iamPolicyService.create).mockReturnValue(
      new Promise(r => {
        resolve = r;
      })
    );
    render(<PoliciesPage />);
    fireEvent.change(screen.getByLabelText('Policy ID'), {
      target: { value: 'sample' },
    });
    fireEvent.change(screen.getByLabelText('Cedar content'), {
      target: { value: 'permit(principal, action, resource);' },
    });
    fireEvent.click(screen.getByRole('button', { name: 'Create' }));
    expect(iamPolicyService.create).toHaveBeenCalledWith(
      'sample',
      'permit(principal, action, resource);',
      '',
      []
    );
    expect(screen.queryByRole('status')).toBeNull();
    resolve({ hrn: 'policy-hrn', content: '', description: null });
    expect(await screen.findByRole('status')).toHaveTextContent(
      'IAM policy created'
    );
  });
  it('keeps HTTP creation success separate from a denied list refresh', async () => {
    const actual = await vi.importActual<
      typeof import('@/features/policies/services/policyApi')
    >('@/features/policies/services/policyApi');
    vi.mocked(iamPolicyService.list).mockImplementation(
      actual.iamPolicyService.list
    );
    vi.mocked(iamPolicyService.create).mockImplementation(
      actual.iamPolicyService.create
    );
    const calls: string[] = [];
    const content = 'permit(principal, action, resource);';
    server.use(
      http.get('/api/v1/iam/policies', () => {
        calls.push('GET denied');
        return HttpResponse.json({ message: 'List denied' }, { status: 403 });
      }),
      http.post('/api/v1/iam/policies', async ({ request }) => {
        expect(await request.json()).toEqual({
          policy_id: 'sample',
          policy_content: content,
          description: '',
          attached_principals: [],
        });
        calls.push('POST accepted');
        return HttpResponse.json({
          hrn: 'hrn:hodei:iam::acme:Policy/sample',
          content,
          description: null,
        });
      })
    );
    render(<PoliciesPage />);
    expect(await screen.findByRole('alert')).toHaveTextContent('List denied');
    expect(screen.queryByRole('status')).toBeNull();
    fireEvent.change(screen.getByLabelText('Policy ID'), {
      target: { value: 'sample' },
    });
    fireEvent.change(screen.getByLabelText('Cedar content'), {
      target: { value: content },
    });
    fireEvent.click(screen.getByRole('button', { name: 'Create' }));
    expect(await screen.findByRole('status')).toHaveTextContent(
      'IAM policy created'
    );
    await waitFor(() =>
      expect(screen.getByRole('alert')).toHaveTextContent(
        'Saved, but the list could not be refreshed: List denied'
      )
    );
    expect(screen.getByRole('status')).toHaveTextContent('IAM policy created');
    expect(calls).toEqual(['GET denied', 'POST accepted', 'GET denied']);
    expect(iamPolicyService.create).toHaveBeenCalledOnce();
    expect(iamPolicyService.list).toHaveBeenCalledTimes(2);
  });
  it('shows refusal without a success message', async () => {
    vi.mocked(iamPolicyService.create).mockRejectedValue({
      status: 403,
      message: 'Permission denied',
    });
    render(<PoliciesPage />);
    fireEvent.change(screen.getByLabelText('Policy ID'), {
      target: { value: 'sample' },
    });
    fireEvent.change(screen.getByLabelText('Cedar content'), {
      target: { value: 'permit;' },
    });
    fireEvent.click(screen.getByRole('button', { name: 'Create' }));
    await waitFor(() =>
      expect(screen.getByRole('alert')).toHaveTextContent('Permission denied')
    );
    expect(screen.queryByRole('status')).toBeNull();
  });
});
