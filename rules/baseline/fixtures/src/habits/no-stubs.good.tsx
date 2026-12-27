export const label = "Pause notifications for now";
export const help = `In a real app, this is what people see`;
export const isMissing = (message: string) => message === "not implemented";
export const placeholder = { text: "placeholder until loaded" };
export function check(name: string): void {
  if (name === "") throw new Error("the name is empty");
}
export const View = () => <p>Not implemented for now</p>;
// Errors of the cache are ignored for now, the next read repairs them.
