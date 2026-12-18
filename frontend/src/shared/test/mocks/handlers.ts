import { http, HttpResponse } from 'msw';

// Mock data for testing
export const mockArtifacts = [
  {
    id: '1',
    name: 'test-artifact-1.0.0.jar',
    groupId: 'com.example',
    artifactId: 'test-artifact',
    version: '1.0.0',
    size: 1024,
    uploadDate: '2024-01-01T00:00:00Z',
    checksum: 'abc123def456',
  },
  {
    id: '2',
    name: 'demo-library-2.1.0.tgz',
    groupId: 'org.demo',
    artifactId: 'demo-library',
    version: '2.1.0',
    size: 2048,
    uploadDate: '2024-01-02T00:00:00Z',
    checksum: 'def456ghi789',
  },
];

export const mockUsers = [
  {
    id: '1',
    username: 'testuser',
    email: 'test@example.com',
    role: 'user',
    createdAt: '2024-01-01T00:00:00Z',
  },
  {
    id: '2',
    username: 'adminuser',
    email: 'admin@example.com',
    role: 'admin',
    createdAt: '2024-01-02T00:00:00Z',
  },
];

// API handlers
export const handlers = [
  // Artifact endpoints
  http.get('/api/artifacts', () => {
    return HttpResponse.json({
      artifacts: mockArtifacts,
      total: mockArtifacts.length,
      page: 1,
      limit: 10,
    });
  }),

  http.get('/api/artifacts/:id', ({ params }) => {
    const artifact = mockArtifacts.find(a => a.id === params.id);
    if (!artifact) {
      return HttpResponse.json(
        { error: 'Artifact not found' },
        { status: 404 }
      );
    }
    return HttpResponse.json(artifact);
  }),

  http.post('/api/artifacts', async ({ request }) => {
    const body = (await request.json()) as any;
    const newArtifact = {
      id: (mockArtifacts.length + 1).toString(),
      ...body,
      uploadDate: new Date().toISOString(),
      checksum: 'mock-checksum-' + Math.random().toString(36).substring(2, 15),
    };
    mockArtifacts.push(newArtifact);
    return HttpResponse.json(newArtifact, { status: 201 });
  }),

  http.delete('/api/artifacts/:id', ({ params }) => {
    const index = mockArtifacts.findIndex(a => a.id === params.id);
    if (index === -1) {
      return HttpResponse.json(
        { error: 'Artifact not found' },
        { status: 404 }
      );
    }
    mockArtifacts.splice(index, 1);
    return HttpResponse.json({ success: true });
  }),

  // User endpoints
  http.get('/api/users', () => {
    return HttpResponse.json({
      users: mockUsers,
      total: mockUsers.length,
    });
  }),

  http.get('/api/users/:id', ({ params }) => {
    const user = mockUsers.find(u => u.id === params.id);
    if (!user) {
      return HttpResponse.json({ error: 'User not found' }, { status: 404 });
    }
    return HttpResponse.json(user);
  }),

  // Search endpoints
  http.get('/api/search', ({ request }) => {
    const url = new URL(request.url);
    const query = url.searchParams.get('q');

    const results = mockArtifacts.filter(
      artifact =>
        artifact.name.toLowerCase().includes(query?.toLowerCase() || '') ||
        artifact.groupId.toLowerCase().includes(query?.toLowerCase() || '') ||
        artifact.artifactId.toLowerCase().includes(query?.toLowerCase() || '')
    );

    return HttpResponse.json({
      results,
      total: results.length,
      query,
    });
  }),

  // Deployment capabilities: a complete-shaped answer of a deployment
  // that wires the catalog surface and declares no token or profile
  // management, like the real one today. Suites that need another
  // answer override it with `server.use`.
  http.get('/api/v1/capabilities', () => {
    return HttpResponse.json({
      formats: [],
      declared_formats: [],
      profiles: [],
      deployment: {
        repository_creation: { available: true },
        catalog_search: { available: true },
        proxy: { available: true },
        apt_snapshots: { available: true },
        rpm_snapshots: { available: true },
        trusted_channel: { available: true },
        promotions: { available: true },
        signed_urls: { available: true },
        trusted_publishers: { available: true },
        investigations: { available: true },
        mcp_registry: { available: true },
        mcp_mirror: { available: true },
        repository_configuration: { available: true },
        mcp_mirror_review: { available: true },
        iam_admin: { available: false },
      },
      actions: [],
    });
  }),

  // Health check
  http.get('/api/health', () => {
    return HttpResponse.json({
      status: 'ok',
      timestamp: new Date().toISOString(),
    });
  }),
];
