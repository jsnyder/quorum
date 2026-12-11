// TP: should match - a cast to `any` bypasses type safety
const a = foo as any;  // ruleid: as-any-cast

const b = (bar as any).baz;  // ruleid: as-any-cast

// FP: should NOT match - a cast to `unknown`
const c = foo as unknown;  // ok: as-any-cast

// FP: should NOT match - a cast to a named type
const d = foo as Record<string, any>;  // ok: as-any-cast
