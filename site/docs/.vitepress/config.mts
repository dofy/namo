import { readFileSync } from 'node:fs'
import { fileURLToPath } from 'node:url'
import { defineConfig, type DefaultTheme } from 'vitepress'

// The released version lives in the Rust crate manifest; read it so the site
// never drifts from Cargo.toml.
const cargoToml = readFileSync(fileURLToPath(new URL('../../../Cargo.toml', import.meta.url)), 'utf8')
const version = cargoToml.match(/^version\s*=\s*"([^"]+)"/m)?.[1]
if (!version) throw new Error('Could not read the package version from Cargo.toml')

const SITE_URL = 'https://namo.phpz.org'
const REPO = 'https://github.com/dofy/namo'
const RELEASE_URL = `${REPO}/releases/tag/v${version}`

function nav(lang: 'en' | 'zh'): DefaultTheme.NavItem[] {
  const p = lang === 'zh' ? '/zh' : ''
  const t = lang === 'zh'
    ? { guide: '指南', modes: '运行模式', reference: '参考', config: '配置', cli: 'CLI', changelog: '更新日志', faq: '常见问题', release: '发布说明' }
    : { guide: 'Guide', modes: 'Run modes', reference: 'Reference', config: 'Configuration', cli: 'CLI', changelog: 'Changelog', faq: 'FAQ', release: 'Release notes' }
  return [
    { text: t.guide, link: `${p}/guide/quick-start`, activeMatch: `^${p}/guide/` },
    { text: t.modes, link: `${p}/modes/`, activeMatch: `^${p}/modes/` },
    {
      text: t.reference,
      activeMatch: `^${p}/reference/`,
      items: [
        { text: t.config, link: `${p}/reference/configuration` },
        { text: t.cli, link: `${p}/reference/cli` },
      ],
    },
    { text: t.faq, link: `${p}/faq` },
    {
      text: `v${version}`,
      items: [
        { text: t.changelog, link: `${p}/changelog` },
        { text: t.release, link: RELEASE_URL },
      ],
    },
  ]
}

function sidebar(lang: 'en' | 'zh'): DefaultTheme.Sidebar {
  const p = lang === 'zh' ? '/zh' : ''
  const zh = lang === 'zh'
  return [
    {
      text: zh ? '开始' : 'Getting started',
      items: [{ text: zh ? '快速开始' : 'Quick start', link: `${p}/guide/quick-start` }],
    },
    {
      text: zh ? '运行模式' : 'Run modes',
      items: [
        { text: zh ? '概览' : 'Overview', link: `${p}/modes/` },
        { text: 'native', link: `${p}/modes/native` },
        { text: 'orca-hub', link: `${p}/modes/orca-hub` },
        { text: 'orca', link: `${p}/modes/orca` },
      ],
    },
    {
      text: zh ? '参考' : 'Reference',
      items: [
        { text: zh ? '配置' : 'Configuration', link: `${p}/reference/configuration` },
        { text: zh ? 'CLI 手册' : 'CLI manual', link: `${p}/reference/cli` },
      ],
    },
    {
      text: zh ? '更多' : 'More',
      items: [
        { text: zh ? '常见问题与排错' : 'FAQ & troubleshooting', link: `${p}/faq` },
        { text: zh ? '更新日志' : 'Changelog', link: `${p}/changelog` },
      ],
    },
  ]
}

export default defineConfig({
  title: 'Namo',
  cleanUrls: true,
  lastUpdated: false,
  sitemap: { hostname: SITE_URL },
  head: [
    ['link', { rel: 'icon', type: 'image/png', href: '/favicon.png' }],
    ['meta', { name: 'theme-color', content: '#f5832a' }],
    ['meta', { property: 'og:type', content: 'website' }],
    ['meta', { property: 'og:site_name', content: 'Namo' }],
    ['meta', { property: 'og:image', content: `${SITE_URL}/images/feishu-cards-preview.en.webp` }],
  ],
  transformPageData(pageData) {
    // Canonical URL per page, matching cleanUrls.
    const path = pageData.relativePath.replace(/(^|\/)index\.md$/, '$1').replace(/\.md$/, '')
    pageData.frontmatter.head ??= []
    pageData.frontmatter.head.push(['link', { rel: 'canonical', href: `${SITE_URL}/${path}` }])
  },
  markdown: {
    config(md) {
      // Replace %NAMO_VERSION% in prose and code blocks with the Cargo.toml version.
      md.core.ruler.after('inline', 'namo-version', (state) => {
        const walk = (tokens: typeof state.tokens) => {
          for (const token of tokens) {
            if (token.content.includes('%NAMO_VERSION%')) {
              token.content = token.content.replaceAll('%NAMO_VERSION%', version)
            }
            if (token.children) walk(token.children)
          }
        }
        walk(state.tokens)
      })
    },
  },
  themeConfig: {
    logo: { src: '/images/namo-logo.webp', alt: 'Namo' },
    socialLinks: [{ icon: 'github', link: REPO }],
    search: {
      provider: 'local',
      options: {
        locales: {
          zh: {
            translations: {
              button: { buttonText: '搜索', buttonAriaLabel: '搜索' },
              modal: {
                displayDetails: '显示详情',
                resetButtonTitle: '清除',
                backButtonTitle: '关闭',
                noResultsText: '没有找到结果',
                footer: { selectText: '选择', navigateText: '切换', closeText: '关闭' },
              },
            },
          },
        },
      },
    },
  },
  locales: {
    root: {
      label: 'English',
      lang: 'en',
      description: 'A single-binary Rust runtime that turns a Feishu/Lark bot into your local AI assistant.',
      themeConfig: {
        nav: nav('en'),
        sidebar: sidebar('en'),
        editLink: { pattern: `${REPO}/edit/main/site/docs/:path`, text: 'Edit this page on GitHub' },
        footer: {
          message: `Released under the MIT License. Current version v${version}.`,
          copyright: 'Copyright © Seven Yu',
        },
      },
    },
    zh: {
      label: '简体中文',
      lang: 'zh-CN',
      link: '/zh/',
      description: 'Rust 单二进制运行时，把飞书/Lark 机器人变成你的本地 AI 助手。',
      themeConfig: {
        nav: nav('zh'),
        sidebar: sidebar('zh'),
        editLink: { pattern: `${REPO}/edit/main/site/docs/:path`, text: '在 GitHub 上编辑此页' },
        footer: {
          message: `基于 MIT 许可发布。当前版本 v${version}。`,
          copyright: 'Copyright © Seven Yu',
        },
        outline: { label: '本页目录', level: [2, 3] },
        docFooter: { prev: '上一页', next: '下一页' },
        lastUpdated: { text: '最后更新' },
        returnToTopLabel: '回到顶部',
        sidebarMenuLabel: '菜单',
        darkModeSwitchLabel: '外观',
        lightModeSwitchTitle: '切换到浅色模式',
        darkModeSwitchTitle: '切换到深色模式',
        langMenuLabel: '切换语言',
        notFound: {
          title: '页面不存在',
          quote: '这个地址没有内容。可能链接已失效，或页面已经移动。',
          linkLabel: '返回首页',
          linkText: '返回首页',
        },
      },
    },
  },
  vite: {
    define: {
      __NAMO_VERSION__: JSON.stringify(version),
    },
  },
})
