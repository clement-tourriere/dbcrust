import { defineConfig } from 'astro/config';
import starlight from '@astrojs/starlight';

export default defineConfig({
  site: 'https://clement-tourriere.github.io',
  base: '/dbcrust',
  // Pages that were merged into another one. Destinations include the base.
  redirects: {
    '/configuration': '/dbcrust/reference/configuration-reference/',
    '/user-guide/password-management': '/dbcrust/user-guide/secret-storage/',
    '/ai-agents/overview': '/dbcrust/ai-agents/quickstart/',
    '/ai-agents/safety': '/dbcrust/ai-agents/quickstart/#read-only-limits',
  },
  integrations: [
    starlight({
      title: 'DBCrust',
      favicon: '/favicon.svg',
      customCss: ['./src/styles/custom.css'],
      social: [
        { icon: 'github', label: 'GitHub', href: 'https://github.com/clement-tourriere/dbcrust' },
      ],
      editLink: {
        baseUrl: 'https://github.com/clement-tourriere/dbcrust/edit/main/docs/src/content/docs/',
      },
      expressiveCode: {
        themes: ['github-dark', 'github-light'],
      },
      sidebar: [
        { label: 'Home', link: '/' },
        {
          label: 'Start here',
          items: [
            { label: 'Quick start', slug: 'quick-start' },
            { label: 'Install and update', slug: 'installation' },
            { label: 'From psql, mysql or redis-cli', slug: 'user-guide/coming-from-psql' },
            { label: 'Upgrade from 0.x', slug: 'reference/upgrading-to-1-0' },
            { label: 'Troubleshooting', slug: 'user-guide/troubleshooting' },
          ],
        },
        {
          label: 'Desktop app',
          collapsed: true,
          items: [
            { label: 'Install and connect', slug: 'user-guide/gui' },
            { label: 'Query and inspect results', slug: 'desktop/workspace' },
          ],
        },
        {
          label: 'Terminal',
          collapsed: true,
          items: [
            { label: 'Use the prompt', slug: 'user-guide/basic-usage' },
            { label: 'Read results and query plans', slug: 'user-guide/advanced-features' },
            { label: 'Save and call a query', slug: 'guides/saved-queries' },
            { label: 'Run scripts and read output', slug: 'guides/scripts' },
            { label: 'AI assistant', slug: 'user-guide/ai-assistant' },
          ],
        },
        {
          label: 'Connections',
          collapsed: true,
          items: [
            { label: 'Save and reopen connections', slug: 'guides/sessions' },
            { label: 'Passwords and secret storage', slug: 'user-guide/secret-storage' },
            { label: 'HashiCorp Vault', slug: 'advanced/vault-integration' },
            { label: 'Docker containers', slug: 'advanced/docker-integration' },
            { label: 'SSH tunnels', slug: 'advanced/ssh-tunneling' },
          ],
        },
        {
          label: 'AI agents',
          collapsed: true,
          items: [
            { label: 'Give an AI agent a database alias', slug: 'user-guide/agent-connections' },
            { label: 'Query from an AI agent', slug: 'ai-agents/quickstart' },
          ],
        },
        {
          label: 'Databases and files',
          collapsed: true,
          items: [
            { label: 'Compare engines', slug: 'engines' },
            { label: 'PostgreSQL', slug: 'user-guide/postgresql' },
            { label: 'MySQL and MariaDB', slug: 'user-guide/mysql' },
            { label: 'SQLite', slug: 'user-guide/sqlite' },
            { label: 'ClickHouse', slug: 'user-guide/clickhouse' },
            { label: 'Parquet, CSV and JSON', slug: 'user-guide/file-formats' },
            { label: 'Redis and Valkey', slug: 'user-guide/redis' },
            { label: 'MongoDB', slug: 'user-guide/mongodb' },
            { label: 'Elasticsearch', slug: 'user-guide/elasticsearch' },
            { label: 'SQL Server', slug: 'user-guide/sqlserver' },
            { label: 'Amazon Redshift', slug: 'user-guide/redshift' },
            { label: 'libSQL and Turso', slug: 'user-guide/libsql' },
            { label: 'InfluxDB', slug: 'user-guide/influxdb' },
            { label: 'White Dragon', slug: 'user-guide/white-dragon' },
          ],
        },
        {
          label: 'Build-only engines',
          collapsed: true,
          items: [
            { label: 'DuckDB', slug: 'user-guide/duckdb', badge: { text: 'source build', variant: 'note' } },
            { label: 'Oracle Database', slug: 'user-guide/oracle', badge: { text: 'source build', variant: 'note' } },
            { label: 'S3, R2 and MinIO', slug: 'user-guide/s3', badge: { text: 'source build', variant: 'note' } },
            { label: 'DynamoDB', slug: 'user-guide/dynamodb', badge: { text: 'source build', variant: 'note' } },
            { label: 'CloudWatch Logs', slug: 'user-guide/cloudwatch-logs', badge: { text: 'source build', variant: 'note' } },
          ],
        },
        {
          label: 'Python and Django',
          collapsed: true,
          items: [
            { label: 'Python API', slug: 'python-api/overview' },
            { label: 'Query from Django', slug: 'python-api/django-integration' },
            { label: 'ORM analyzer', slug: 'django-analyzer' },
            { label: 'Middleware', slug: 'django/middleware' },
            { label: 'Dashboard', slug: 'django/dashboard' },
            { label: 'Management commands', slug: 'django/management-commands' },
          ],
        },
        {
          label: 'Reference',
          collapsed: true,
          items: [
            { label: 'Command line', slug: 'reference/cli' },
            { label: 'Backslash commands', slug: 'reference/backslash-commands' },
            { label: 'Connection URLs', slug: 'reference/url-schemes' },
            { label: 'Configuration', slug: 'reference/configuration-reference' },
            { label: 'Build from source', slug: 'user-guide/development' },
            { label: 'Stability', slug: 'reference/stability' },
          ],
        },
      ],
    }),
  ],
});
