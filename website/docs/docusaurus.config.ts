import type {Config} from '@docusaurus/types';
import type * as Preset from '@docusaurus/preset-classic';
import {themes as prismThemes} from 'prism-react-renderer';
import githubRelativeLinks from './plugins/github-relative-links.mjs';

const config: Config = {
  title: 'Microwave Server',
  tagline: 'A Rust reimplementation of the Chef Infra Server API',
  favicon: 'img/favicon.svg',

  url: 'https://rmoriz.github.io',
  baseUrl: '/microwave-development/docs/',
  organizationName: 'rmoriz',
  projectName: 'microwave-development',

  trailingSlash: true,

  // Pages serves its own header defaults and gives no header configuration, so
  // the security policy rides along as `<meta http-equiv>` tags, like the
  // homepage does. `X-Frame-Options` cannot be a meta tag, so `frame-ancestors
  // 'none'` carries that job — but `frame-ancestors` is ignored inside a meta
  // policy, so framing is only actually enforced with a header layer in front
  // of the site. `data:` under `img-src` is needed for the theme's
  // inline SVG icons; the site ships no web fonts, so `font-src` stays `'self'`.
  headTags: [
    {
      tagName: 'meta',
      attributes: {
        'http-equiv': 'Content-Security-Policy',
        content:
          "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; font-src 'self'; base-uri 'self'; form-action 'self'; frame-ancestors 'none'",
      },
    },
    {
      tagName: 'meta',
      attributes: {'http-equiv': 'X-Content-Type-Options', content: 'nosniff'},
    },
    {
      tagName: 'meta',
      attributes: {'http-equiv': 'X-XSS-Protection', content: '1'},
    },
    {
      tagName: 'meta',
      attributes: {'http-equiv': 'Referrer-Policy', content: 'no-referrer'},
    },
  ],

  onBrokenLinks: 'throw',
  // `docs/remaining-work.md` marks its gap anchors with raw `<a id="...">`
  // elements, which Docusaurus does not count as headings; the anchors work,
  // so warn instead of failing the build.
  onBrokenAnchors: 'warn',
  onDuplicateRoutes: 'throw',

  i18n: {
    defaultLocale: 'en',
    locales: ['en'],
  },

  presets: [
    [
      'classic',
      {
        docs: {
          // One source of truth: the guides stay in the repository's `docs/`
          // folder, the site renders a curated subset of them.
          path: '../../docs',
          routeBasePath: '/',
          sidebarPath: './sidebars.ts',
          include: [
            'index.md',
            'crates.md',
            'deployment.md',
            'kubernetes.md',
            'multi-tenant-mode.md',
            'cookbook.md',
            'mcp.md',
            'converge-streaming.md',
            'request-limits.md',
            'quotas.md',
            'opentelemetry.md',
            'debian-package.md',
            'http-parity.md',
            'conformance.md',
            'load-test.md',
            'docker-e2e.md',
            'remaining-work.md',
            'pedant-report.md',
            'pedant-extended-report.md',
          ],
          remarkPlugins: [githubRelativeLinks],
          editUrl:
            'https://github.com/rmoriz/microwave-development/edit/main/docs/',
        },
        blog: false,
        pages: false,
        theme: {
          customCss: './src/css/custom.css',
        },
      } satisfies Preset.Options,
    ],
  ],

  themeConfig: {
    image: 'img/og.png',
    colorMode: {
      defaultMode: 'dark',
      disableSwitch: false,
      respectPrefersColorScheme: true,
    },
    navbar: {
      title: 'Microwave Server',
      logo: {
        alt: 'Microwave Server',
        src: 'img/favicon.svg',
      },
      items: [
        {type: 'doc', docId: 'index', label: 'Overview', position: 'left'},
        {
          type: 'doc',
          docId: 'deployment',
          label: 'Deploy',
          position: 'left',
        },
        {type: 'doc', docId: 'mcp', label: 'MCP', position: 'left'},
        {type: 'doc', docId: 'cookbook', label: 'Cookbook', position: 'left'},
        {
          href: 'https://rmoriz.github.io/microwave-development/',
          label: 'Homepage',
          position: 'right',
        },
        {
          href: 'https://github.com/rmoriz/microwave-development',
          label: 'GitHub',
          position: 'right',
        },
      ],
    },
    footer: {
      style: 'dark',
      links: [
        {
          title: 'Guides',
          items: [
            {label: 'Deployment', to: '/deployment'},
            {label: 'MCP endpoint', to: '/mcp'},
            {label: 'Debian packages', to: '/debian-package'},
            {label: 'Docker e2e stack', to: '/docker-e2e'},
            {label: 'Chef cookbook', to: '/cookbook'},
          ],
        },
        {
          title: 'Verification',
          items: [
            {label: 'Pedant results', to: '/pedant-report'},
            {label: 'Extended results', to: '/pedant-extended-report'},
            {label: 'Remaining work', to: '/remaining-work'},
          ],
        },
        {
          title: 'Project',
          items: [
            {
              label: 'Homepage',
              href: 'https://rmoriz.github.io/microwave-development/',
            },
            {
              label: 'Source',
              href: 'https://github.com/rmoriz/microwave-development',
            },
          ],
        },
      ],
      copyright: `Microwave Server is an independent project, not affiliated with or endorsed by Progress. Built with Docusaurus.`,
    },
    prism: {
      // The classic preset defaults to the dark Palenight theme in both modes,
      // which leaves a dark slab on the paper background.
      theme: prismThemes.github,
      darkTheme: prismThemes.nightOwl,
      additionalLanguages: ['bash', 'toml', 'ruby', 'rust', 'json'],
    },
  } satisfies Preset.ThemeConfig,
};

export default config;
