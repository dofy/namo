<script setup lang="ts">
import { computed, ref } from 'vue'
import { useData } from 'vitepress'

const { lang } = useData()
const zh = computed(() => lang.value.startsWith('zh'))
const version = __NAMO_VERSION__
const command = 'brew install dofy/tap/namo'
const copied = ref(false)

async function copy() {
  try {
    await navigator.clipboard.writeText(command)
    copied.value = true
    setTimeout(() => (copied.value = false), 1600)
  } catch {
    // Clipboard access can be denied; the command stays selectable.
  }
}
</script>

<template>
  <div class="hero-install">
    <div class="install-box">
      <span class="prompt" aria-hidden="true">$</span>
      <code>{{ command }}</code>
      <button type="button" class="copy" @click="copy" :aria-label="zh ? '复制安装命令' : 'Copy install command'">
        {{ copied ? (zh ? '已复制' : 'Copied') : (zh ? '复制' : 'Copy') }}
      </button>
    </div>
    <p class="meta">
      <a :href="`https://github.com/dofy/namo/releases/tag/v${version}`" target="_blank" rel="noopener">v{{ version }}</a>
      <span aria-hidden="true">·</span>
      <span>macOS · Linux</span>
      <span aria-hidden="true">·</span>
      <span>MIT</span>
    </p>
  </div>
</template>

<style scoped>
.hero-install {
  margin-top: 28px;
  max-width: 560px;
}
.install-box {
  display: flex;
  align-items: center;
  gap: 10px;
  padding: 10px 10px 10px 16px;
  border: 1px solid var(--vp-c-divider);
  border-radius: 10px;
  background: var(--vp-c-bg-soft);
  font-family: var(--vp-font-family-mono);
  font-size: 14px;
}
.prompt {
  color: var(--vp-c-text-3);
  user-select: none;
}
code {
  flex: 1;
  overflow-x: auto;
  white-space: nowrap;
  color: var(--vp-c-text-1);
  background: none;
  padding: 0;
}
.copy {
  flex: none;
  padding: 4px 12px;
  border: 1px solid var(--vp-c-divider);
  border-radius: 6px;
  font-family: var(--vp-font-family-base);
  font-size: 13px;
  font-weight: 500;
  color: var(--vp-c-text-2);
  background: var(--vp-c-bg);
  transition: color 0.2s, border-color 0.2s;
}
.copy:hover {
  color: var(--vp-c-brand-1);
  border-color: var(--vp-c-brand-1);
}
.meta {
  display: flex;
  gap: 8px;
  margin-top: 10px;
  font-size: 13px;
  color: var(--vp-c-text-3);
}
.meta a {
  color: var(--vp-c-brand-1);
  font-weight: 500;
}
@media (max-width: 959px) {
  .hero-install {
    margin-left: auto;
    margin-right: auto;
  }
  .meta {
    justify-content: center;
  }
}
</style>
