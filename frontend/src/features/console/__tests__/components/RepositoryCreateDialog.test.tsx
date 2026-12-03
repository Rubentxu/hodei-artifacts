  it('preselects the format and modality a capability cell asks for', async () => {
    render(
      <RepositoryCreateDialog
        open
        onClose={() => {}}
        initialSelection={{ format: 'npm', mode: 'proxy' }}
      />
    );

    await screen.findByRole('option', { name: 'npm' });
    expect(screen.getByRole('combobox')).toHaveValue('npm');
    expect(screen.getByRole('radio', { name: /Proxy/ })).toBeChecked();
    expect(screen.getByRole('radio', { name: /Hosted/ })).not.toBeChecked();
  });

  it('opens unchanged when no initial selection is asked for', async () => {
    render(<RepositoryCreateDialog open onClose={() => {}} />);

    await screen.findByRole('option', { name: 'Raw' });
    expect(screen.getByRole('combobox')).toHaveValue('');
    expect(
      screen.queryByRole('radio', { checked: true })
    ).not.toBeInTheDocument();
  });

  it('marks experimental formats and displays their experimental note', async () => {
    const user = userEvent.setup();
    server.use(
      http.get('/api/v1/capabilities', () =>
        HttpResponse.json({
          formats: [
            {
              name: 'apm',
              experimental: true,
              modes: ['hosted'],
              operations: [
                {
                  mode: 'hosted',
                  dialect: 'apm-registry',
                  declarable: true,
                  served: true,
                  accreditation: 'native_client',
                  accredited_with_native_client: true,
                  experimental: true,
                  note: 'experimental format: APM Registry HTTP API v1 hosted skills distribution; protocol and client behavior may evolve before GA',
                },
              ],
            },
          ],
          deployment: {
            repository_creation: { available: true },
          },
        })
      )
    );

    render(<RepositoryCreateDialog open onClose={() => {}} />);

    await screen.findByRole('option', { name: 'APM (Experimental)' });
    await user.selectOptions(screen.getByRole('combobox'), 'apm');

    expect(screen.getByText(/apm-registry · Experimental/)).toBeInTheDocument();
    expect(
      screen.getByText(
        /experimental format: APM Registry HTTP API v1 hosted skills distribution/
      )
    ).toBeInTheDocument();
  });
});
