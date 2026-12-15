import { defineConfig } from 'astro/config';
import starlight from '@astrojs/starlight';

export default defineConfig({
  site: 'https://clement-tourriere.github.io',
  base: '/dbcrust',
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
        {
          label: 'Getting Started',
          items: [
            { label: 'Quick Start', slug: 'quick-start' },
            { label: 'Installation', slug: 'installation' },
            { label: 'Configuration', slug: 'configuration' },
          ],
        },
        {
          label: 'User Guide',
          items: [
            { label: 'Basic Usage', slug: 'user-guide/basic-usage' },
            { label: 'AI Assistant', slug: 'user-guide/ai-assistant' },
            { label: 'Desktop GUI', slug: 'user-guide/gui' },
            { label: 'Advanced Features', slug: 'user-guide/advanced-features' },
            { label: 'Performance Analysis', slug: 'user-guide/performance-analysis' },
            { label: 'Query files with SQL', slug: 'user-guide/file-formats' },
            { label: 'MongoDB', slug: 'user-guide/mongodb' },
            { label: 'Elasticsearch', slug: 'user-guide/elasticsearch' },
            { label: 'White Dragon', slug: 'user-guide/white-dragon' },
            { label: 'Redis & Valkey', slug: 'user-guide/redis' },
            { label: 'SQL Server', slug: 'user-guide/sqlserver' },
            { label: 'Amazon Redshift', slug: 'user-guide/redshift' },
            { label: 'libSQL & Turso', slug: 'user-guide/libsql' },
            { label: 'InfluxDB', slug: 'user-guide/influxdb' },
            { label: 'Amazon S3 & R2', slug: 'user-guide/s3' },
            { label: 'Amazon DynamoDB', slug: 'user-guide/dynamodb' },
            { label: 'Amazon CloudWatch Logs', slug: 'user-guide/cloudwatch-logs' },
            { label: 'DuckDB & DuckLake', slug: 'user-guide/duckdb' },
            { label: 'Password Management', slug: 'user-guide/password-management' },
            { label: 'Secret Storage', slug: 'user-guide/secret-storage' },
            { label: 'Agent Connections', slug: 'user-guide/agent-connections' },
            { label: 'Troubleshooting', slug: 'user-guide/troubleshooting' },
            { label: 'Development', slug: 'user-guide/development' },
          ],
        },
        {
          label: 'AI Agents',
          items: [
            { label: 'Overview', slug: 'ai-agents/overview' },
            { label: 'Quickstart', slug: 'ai-agents/quickstart' },
            { label: 'Safety & Guardrails', slug: 'ai-agents/safety' },
          ],
        },
        {
          label: 'Django Integration',
          items: [
            { label: 'ORM Analyzer', slug: 'django-analyzer' },
            { label: 'Middleware', slug: 'django/middleware' },
            { label: 'Dashboard', slug: 'django/dashboard' },
            { label: 'Management Commands', slug: 'django/management-commands' },
            { label: 'CI/CD Integration', slug: 'django/ci-integration' },
            { label: 'Team Workflows', slug: 'django/team-workflows' },
          ],
        },
        {
          label: 'Python API',
          items: [
            { label: 'Overview', slug: 'python-api/overview' },
            { label: 'Direct Execution', slug: 'python-api/direct-execution' },
            { label: 'Client Classes', slug: 'python-api/client-classes' },
            { label: 'Django Integration', slug: 'python-api/django-integration' },
            { label: 'Error Handling', slug: 'python-api/error-handling' },
            { label: 'Examples', slug: 'python-api/examples' },
          ],
        },
        {
          label: 'Advanced',
          items: [
            { label: 'SSH Tunneling', slug: 'advanced/ssh-tunneling' },
            { label: 'Vault Integration', slug: 'advanced/vault-integration' },
            { label: 'Docker Integration', slug: 'advanced/docker-integration' },
            { label: 'Security', slug: 'advanced/security' },
          ],
        },
        {
          label: 'Reference',
          items: [
            { label: 'Backslash Commands', slug: 'reference/backslash-commands' },
            { label: 'URL Schemes', slug: 'reference/url-schemes' },
            { label: 'Configuration Reference', slug: 'reference/configuration-reference' },
            { label: 'Stability', slug: 'reference/stability' },
          ],
        },
      ],
    }),
  ],
});
