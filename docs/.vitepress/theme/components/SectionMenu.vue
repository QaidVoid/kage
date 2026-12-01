<script setup lang="ts">
import { useData, useRoute } from "vitepress";

const { theme } = useData();
const route = useRoute();
const sections = theme.value.sections ?? [];
</script>

<template>
  <details class="kage-menu">
    <summary class="kage-menu__summary">sections</summary>
    <nav class="kage-menu__nav" aria-label="Documentation sections">
      <div
        v-for="section in sections"
        :key="section.label"
        class="kage-menu__section"
      >
        <div class="kage-menu__label">
          <span class="kage-menu__glyph">{{ section.glyph }}</span>
          <span>{{ section.label }}</span>
        </div>
        <ul class="kage-menu__list">
          <li v-for="item in section.items" :key="item.link">
            <a
              :href="item.link"
              class="kage-menu__link"
              :class="{ 'is-active': route.path === item.link }"
            >
              {{ item.text }}
            </a>
          </li>
        </ul>
      </div>
    </nav>
  </details>
</template>
