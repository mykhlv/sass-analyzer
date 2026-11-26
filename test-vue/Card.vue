<template>
  <div class="card"><slot /></div>
</template>

<style lang="scss">
@use "variables";
@use "mixins";

.card {
  @include mixins.ring(1px);
  color: variables.$brand;
  width: $undefined;
}
</style>

<style lang="scss" scoped>
.card {
  margin: 0;
}
</style>
