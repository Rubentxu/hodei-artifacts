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
