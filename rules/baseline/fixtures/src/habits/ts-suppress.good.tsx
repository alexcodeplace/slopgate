// Never write @ts-ignore here.
/* The compiler reads @ts-expect-error only at the start of a comment. */
export const text = "// @ts-ignore";
export const list = `
// @ts-nocheck
`;
// @ts-check
