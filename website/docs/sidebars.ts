import type {SidebarsConfig} from '@docusaurus/plugin-content-docs';

const sidebars: SidebarsConfig = {
  docs: [
    {type: 'doc', id: 'index', label: 'Overview'},
    {type: 'doc', id: 'crates', label: 'Crate map'},
    {
      type: 'category',
      label: 'Operator guides',
      collapsed: false,
      items: [
        {type: 'doc', id: 'deployment', label: 'Deployment'},
        {type: 'doc', id: 'kubernetes', label: 'Kubernetes (Helm)'},
        {type: 'doc', id: 'multi-tenant-mode', label: 'Multi-tenant mode (MTM)'},
        {type: 'doc', id: 'cookbook', label: 'Chef cookbook'},
        {type: 'doc', id: 'mcp', label: 'MCP endpoint'},
        {type: 'doc', id: 'converge-streaming', label: 'Live converge logs'},
        {type: 'doc', id: 'request-limits', label: 'Request limits'},
        {type: 'doc', id: 'quotas', label: 'Object quotas'},
        {type: 'doc', id: 'opentelemetry', label: 'OpenTelemetry metrics'},
        {type: 'doc', id: 'debian-package', label: 'Debian packages'},
        {type: 'doc', id: 'http-parity', label: 'HTTP API parity'},
        {type: 'doc', id: 'conformance', label: 'Conformance harness'},
        {type: 'doc', id: 'load-test', label: 'Load test'},
        {type: 'doc', id: 'docker-e2e', label: 'Docker e2e stack'},
      ],
    },
    {
      type: 'category',
      label: 'Verification',
      collapsed: false,
      items: [
        {type: 'doc', id: 'pedant-report', label: 'Pedant results'},
        {
          type: 'doc',
          id: 'pedant-extended-report',
          label: 'Extended pedant results',
        },
        {type: 'doc', id: 'remaining-work', label: 'Remaining work'},
      ],
    },
  ],
};

export default sidebars;
