<template>
  <div class="app"><slot /></div>
</template>

<script setup lang="ts">
// empty
</script>

<style lang="scss" scoped>
@use "variables";

.app {
  color: variables.$brand;
  padding: variables.$gap;
}
</style>
