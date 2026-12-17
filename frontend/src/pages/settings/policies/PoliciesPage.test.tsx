import { fireEvent, render, screen, waitFor } from '@testing-library/react';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import { http, HttpResponse } from 'msw';
import { server } from '@/shared/test/mocks/server';
import PoliciesPage from './PoliciesPage';
import { iamPolicyService } from '@/features/policies/services/policyApi';
import type * as policyApiModule from '@/features/policies/services/policyApi';

vi.mock('@/features/policies/services/policyApi', () => ({
  iamPolicyService: {
    list: vi.fn(),
    get: vi.fn(),
    create: vi.fn(),
    update: vi.fn(),
    delete: vi.fn(),
    evaluate: vi.fn(),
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
    fireEvent.change(await screen.findByLabelText('Policy ID'), {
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
  it('offers no creation form when the load is refused with 403', async () => {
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
    server.use(
      http.get('/api/v1/iam/policies', () => {
        calls.push('GET denied');
        return HttpResponse.json({ message: 'List denied' }, { status: 403 });
      }),
      http.post('/api/v1/iam/policies', () => {
        calls.push('POST attempted');
        return HttpResponse.json(
          { message: 'Permission denied' },
          { status: 403 }
        );
      })
    );
    render(<PoliciesPage />);
    expect(await screen.findByRole('alert')).toHaveTextContent('List denied');
    expect(
      screen.getByText(/do not have permission to manage IAM policies/)
    ).toBeInTheDocument();
    expect(screen.queryByLabelText('Policy ID')).toBeNull();
    expect(screen.queryByLabelText('Cedar content')).toBeNull();
    expect(screen.queryByRole('button', { name: 'Create' })).toBeNull();
    expect(screen.queryByRole('status')).toBeNull();
    expect(calls).toEqual(['GET denied']);
    expect(iamPolicyService.create).not.toHaveBeenCalled();
  });
  it('offers the creation form when the load is admitted with 200', async () => {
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
        calls.push('GET admitted');
        return HttpResponse.json({
          policies: [],
          page_info: { has_next_page: false },
        });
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
    fireEvent.change(await screen.findByLabelText('Policy ID'), {
      target: { value: 'sample' },
    });
    fireEvent.change(screen.getByLabelText('Cedar content'), {
      target: { value: content },
    });
    fireEvent.click(screen.getByRole('button', { name: 'Create' }));
    expect(await screen.findByRole('status')).toHaveTextContent(
      'IAM policy created'
    );
    expect(calls).toEqual(['GET admitted', 'POST accepted', 'GET admitted']);
    expect(iamPolicyService.create).toHaveBeenCalledOnce();
  });
  it.each(['Create', 'Update'] as const)(
    'shows the legacy IAM validation refusal for %s without announcing success',
    async operation => {
      const actual = await vi.importActual<
        typeof import('@/features/policies/services/policyApi')
      >('@/features/policies/services/policyApi');
      vi.mocked(iamPolicyService.list).mockImplementation(
        actual.iamPolicyService.list
      );
      vi.mocked(iamPolicyService.get).mockImplementation(
        actual.iamPolicyService.get
      );
      vi.mocked(iamPolicyService.create).mockImplementation(
        actual.iamPolicyService.create
      );
      vi.mocked(iamPolicyService.update).mockImplementation(
        actual.iamPolicyService.update
      );
      const hrn = 'hrn:hodei:iam::acme:Policy/sample';
      const calls: string[] = [];
      const rejectContent = async (request: Request) => {
        const body = await request.json();
        expect(body).toEqual(
          operation === 'Create'
            ? {
                policy_id: 'sample',
                policy_content: '   ',
                description: '',
                attached_principals: [],
              }
            : {
                policy_hrn: hrn,
                policy_content: '   ',
                description: '',
              }
        );
        calls.push(operation);
        return HttpResponse.json(
          {
            error: 'Policy content cannot be empty',
            status: 400,
          },
          { status: 400 }
        );
      };
      server.use(
        http.get('/api/v1/iam/policies', () => {
          calls.push('list');
          return HttpResponse.json({
            policies: [{ hrn, name: 'sample', description: null }],
            page_info: { has_next_page: false },
          });
        }),
        http.post('/api/v1/iam/policies/get', async ({ request }) => {
          expect(await request.json()).toEqual({ policy_hrn: hrn });
          calls.push('get');
          return HttpResponse.json({
            hrn,
            name: 'sample',
            content: 'permit(principal, action, resource);',
            description: null,
            attached_principals: [],
          });
        }),
        http.post('/api/v1/iam/policies', ({ request }) =>
          rejectContent(request)
        ),
        http.put('/api/v1/iam/policies/update', ({ request }) =>
          rejectContent(request)
        )
      );
      render(<PoliciesPage />);
      await screen.findByRole('button', { name: 'Edit' });
      if (operation === 'Update') {
        fireEvent.click(screen.getByRole('button', { name: 'Edit' }));
        await screen.findByRole('button', { name: 'Update' });
      } else {
        fireEvent.change(await screen.findByLabelText('Policy ID'), {
          target: { value: 'sample' },
        });
      }
      fireEvent.change(screen.getByLabelText('Cedar content'), {
        target: { value: '   ' },
      });
      fireEvent.click(screen.getByRole('button', { name: operation }));
      expect(await screen.findByRole('alert')).toHaveTextContent(
        'Policy content cannot be empty'
      );
      expect(screen.queryByRole('status')).toBeNull();
      expect(screen.getByLabelText('Cedar content')).toHaveValue('   ');
      expect(calls).toEqual(
        operation === 'Create' ? ['list', 'Create'] : ['list', 'get', 'Update']
      );
    }
  );

  it('renders server message markup as text, never as HTML', async () => {
    const actual = await vi.importActual<
      typeof import('@/features/policies/services/policyApi')
    >('@/features/policies/services/policyApi');
    vi.mocked(iamPolicyService.create).mockImplementation(
      actual.iamPolicyService.create
    );
    const message = 'Invalid policy content: <img src=x onerror=alert(1)>';
    server.use(
      http.post('/api/v1/iam/policies', () =>
        HttpResponse.json({ error: message, status: 400 }, { status: 400 })
      )
    );
    render(<PoliciesPage />);
    fireEvent.change(await screen.findByLabelText('Policy ID'), {
      target: { value: 'sample' },
    });
    fireEvent.change(screen.getByLabelText('Cedar content'), {
      target: { value: 'permit;' },
    });
    fireEvent.click(screen.getByRole('button', { name: 'Create' }));
    const alert = await screen.findByRole('alert');
    expect(alert).toHaveTextContent(message);
    expect(alert.querySelector('img')).toBeNull();
    expect(screen.queryByRole('status')).toBeNull();
  });

  it('simulates an IAM decision and shows the answer as it came', async () => {
    vi.mocked(iamPolicyService.evaluate).mockResolvedValue({
      decision: true,
      reason: 'A policy attached to the principal permits this action.',
      determining_policies: ['sample'],
      policy_ids_evaluated: ['sample', 'other'],
      schema_version: 'v1',
    });
    render(<PoliciesPage />);
    fireEvent.change(await screen.findByLabelText('Principal HRN'), {
      target: { value: 'hrn:hodei:iam::acme:User/alice' },
    });
    fireEvent.change(screen.getByLabelText('Action'), {
      target: { value: 'GetUser' },
    });
    fireEvent.change(screen.getByLabelText('Resource HRN'), {
      target: { value: 'hrn:hodei:iam::acme:User/bob' },
    });
    expect(
      screen.getByText(/saves nothing and grants nothing/)
    ).toBeInTheDocument();
    fireEvent.click(screen.getByRole('button', { name: 'Simulate decision' }));
    expect(iamPolicyService.evaluate).toHaveBeenCalledWith(
      'hrn:hodei:iam::acme:User/alice',
      'GetUser',
      'hrn:hodei:iam::acme:User/bob'
    );
    expect(
      await screen.findByTestId('access-policy-sim-decision')
    ).toHaveTextContent('Decision: Allowed');
    expect(screen.getByTestId('access-policy-sim-reason')).toHaveTextContent(
      'A policy attached to the principal permits this action.'
    );
    expect(
      screen.getByText(/Determining policies: sample/)
    ).toBeInTheDocument();
    expect(
      screen.getByText(/Policies evaluated: sample, other/)
    ).toBeInTheDocument();
    expect(screen.getByText(/Schema version: v1/)).toBeInTheDocument();
    expect(screen.queryByRole('status')).toBeNull();
  });

  it('posts the exact evaluation body and paints a denial from the server', async () => {
    const actual = await vi.importActual<typeof policyApiModule>(
      '@/features/policies/services/policyApi'
    );
    vi.mocked(iamPolicyService.list).mockImplementation(
      actual.iamPolicyService.list
    );
    vi.mocked(iamPolicyService.evaluate).mockImplementation(
      actual.iamPolicyService.evaluate
    );
    const calls: string[] = [];
    server.use(
      http.get('/api/v1/iam/policies', () => {
        calls.push('list');
        return HttpResponse.json({
          policies: [],
          page_info: { has_next_page: false },
        });
      }),
      http.post('/api/v1/iam/evaluate', async ({ request }) => {
        expect(await request.json()).toEqual({
          principal_hrn: 'hrn:hodei:iam::acme:User/alice',
          action: 'DeleteUser',
          resource_hrn: 'hrn:hodei:iam::acme:User/bob',
        });
        calls.push('evaluate');
        return HttpResponse.json({
          decision: false,
          reason: 'No policy permits this action.',
          determining_policies: [],
          policy_ids_evaluated: ['sample'],
        });
      })
    );
    render(<PoliciesPage />);
    fireEvent.change(await screen.findByLabelText('Principal HRN'), {
      target: { value: 'hrn:hodei:iam::acme:User/alice' },
    });
    fireEvent.change(screen.getByLabelText('Action'), {
      target: { value: 'DeleteUser' },
    });
    fireEvent.change(screen.getByLabelText('Resource HRN'), {
      target: { value: 'hrn:hodei:iam::acme:User/bob' },
    });
    fireEvent.click(screen.getByRole('button', { name: 'Simulate decision' }));
    expect(
      await screen.findByTestId('access-policy-sim-decision')
    ).toHaveTextContent('Decision: Denied');
    expect(screen.getByTestId('access-policy-sim-reason')).toHaveTextContent(
      'No policy permits this action.'
    );
    expect(screen.getByText(/Determining policies: None/)).toBeInTheDocument();
    expect(calls).toEqual(['list', 'evaluate']);
  });

  it('reports a failed simulation as an error and shows no decision', async () => {
    const actual = await vi.importActual<typeof policyApiModule>(
      '@/features/policies/services/policyApi'
    );
    vi.mocked(iamPolicyService.list).mockImplementation(
      actual.iamPolicyService.list
    );
    vi.mocked(iamPolicyService.evaluate).mockImplementation(
      actual.iamPolicyService.evaluate
    );
    server.use(
      http.get('/api/v1/iam/policies', () =>
        HttpResponse.json({
          policies: [],
          page_info: { has_next_page: false },
        })
      ),
      http.post('/api/v1/iam/evaluate', () =>
        HttpResponse.json(
          { error: 'Invalid principal HRN format', status: 400 },
          { status: 400 }
        )
      )
    );
    render(<PoliciesPage />);
    fireEvent.change(await screen.findByLabelText('Principal HRN'), {
      target: { value: 'not-an-hrn' },
    });
    fireEvent.change(screen.getByLabelText('Action'), {
      target: { value: 'GetUser' },
    });
    fireEvent.change(screen.getByLabelText('Resource HRN'), {
      target: { value: 'hrn:hodei:iam::acme:User/bob' },
    });
    fireEvent.click(screen.getByRole('button', { name: 'Simulate decision' }));
    expect(
      await screen.findByTestId('access-policy-sim-error')
    ).toHaveTextContent('Invalid principal HRN format');
    expect(screen.queryByTestId('access-policy-sim-result')).toBeNull();
    expect(screen.getByLabelText('Principal HRN')).toHaveValue('not-an-hrn');
  });

  it('offers no simulation form when the load is refused with 403', async () => {
    const actual = await vi.importActual<typeof policyApiModule>(
      '@/features/policies/services/policyApi'
    );
    vi.mocked(iamPolicyService.list).mockImplementation(
      actual.iamPolicyService.list
    );
    vi.mocked(iamPolicyService.evaluate).mockImplementation(
      actual.iamPolicyService.evaluate
    );
    const calls: string[] = [];
    server.use(
      http.get('/api/v1/iam/policies', () => {
        calls.push('list denied');
        return HttpResponse.json({ message: 'List denied' }, { status: 403 });
      }),
      http.post('/api/v1/iam/evaluate', () => {
        calls.push('evaluate attempted');
        return HttpResponse.json(
          { error: 'Permission denied', status: 403 },
          { status: 403 }
        );
      })
    );
    render(<PoliciesPage />);
    expect(await screen.findByRole('alert')).toHaveTextContent('List denied');
    expect(screen.queryByTestId('access-policy-simulation')).toBeNull();
    expect(screen.queryByLabelText('Principal HRN')).toBeNull();
    expect(screen.queryByLabelText('Action')).toBeNull();
    expect(screen.queryByLabelText('Resource HRN')).toBeNull();
    expect(
      screen.queryByRole('button', { name: 'Simulate decision' })
    ).toBeNull();
    expect(calls).toEqual(['list denied']);
    expect(iamPolicyService.evaluate).not.toHaveBeenCalled();
  });

  it('shows refusal without a success message', async () => {
    vi.mocked(iamPolicyService.create).mockRejectedValue({
      status: 403,
      message: 'Permission denied',
    });
    render(<PoliciesPage />);
    fireEvent.change(await screen.findByLabelText('Policy ID'), {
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
    expect(screen.getByLabelText('Policy ID')).toBeInTheDocument();
    expect(screen.getByLabelText('Cedar content')).toBeInTheDocument();
  });
});
