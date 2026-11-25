/**
 * Whether a secret is anywhere on the page: in the markup (attributes such as title, href or
 * aria-label included), in the text, or in a control's live value. `except` is a control the
 * operator typed the secret into, which may hold it: everywhere else must not.
 */
export function pageHolds(secret: string, except?: HTMLElement): boolean {
  const controls = [...document.querySelectorAll("input, textarea, select")] as (
    | HTMLInputElement
    | HTMLTextAreaElement
    | HTMLSelectElement
  )[];
  const markup =
    except === undefined
      ? document.documentElement.outerHTML
      : document.documentElement.outerHTML.replaceAll(except.outerHTML, "");
  return (
    markup.includes(secret) ||
    (document.body.textContent ?? "").includes(secret) ||
    controls.some((control) => control !== except && control.value.includes(secret))
  );
}
