/** A small, accessible WebView menu over the existing settings <select> model.
 * WebView2 paints native option popups outside CSS, so the original select stays
 * as the value/change-event source while this button owns the visible menu.
 */
let refreshAll: (() => void) | null = null;

export function refreshStyledSelects(): void {
  refreshAll?.();
}

export function installStyledSelects(): void {
  const selects = Array.from(document.querySelectorAll<HTMLSelectElement>(
    ".panel-body select.select, .panel-body select.select-control, .panel-body .preview-editor-grid select",
  ));
  if (selects.length === 0) return;

  const refreshers: Array<() => void> = [];
  let openMenu: HTMLElement | null = null;
  let openTrigger: HTMLButtonElement | null = null;
  let activeIndex = 0;
  let openSelect: HTMLSelectElement | null = null;

  const close = (restoreFocus = false): void => {
    openMenu?.remove();
    openTrigger?.setAttribute("aria-expanded", "false");
    openTrigger?.removeAttribute("aria-activedescendant");
    if (restoreFocus) openTrigger?.focus();
    openMenu = null;
    openTrigger = null;
    openSelect = null;
  };

  const moveActive = (index: number): void => {
    if (!openMenu || !openSelect) return;
    const items = Array.from(openMenu.querySelectorAll<HTMLElement>("[role='option']"));
    if (items.length === 0) return;
    activeIndex = Math.max(0, Math.min(items.length - 1, index));
    items.forEach((item, itemIndex) => {
      item.classList.toggle("is-active", itemIndex === activeIndex);
      item.setAttribute("aria-selected", String(openSelect?.selectedIndex === itemIndex));
    });
    items[activeIndex].scrollIntoView({ block: "nearest" });
    openTrigger?.setAttribute("aria-activedescendant", items[activeIndex].id);
  };

  const show = (select: HTMLSelectElement, trigger: HTMLButtonElement): void => {
    if (select.disabled) return;
    if (openTrigger === trigger) { close(); return; }
    close();
    const menu = document.createElement("div");
    menu.className = "styled-select-menu";
    menu.id = `${select.id}-menu`;
    menu.setAttribute("role", "listbox");
    menu.setAttribute("aria-label", select.getAttribute("aria-label") || "选择选项");
    const options = Array.from(select.options);
    options.forEach((option, index) => {
      const item = document.createElement("div");
      item.id = `${select.id}-option-${index}`;
      item.className = "styled-select-option";
      item.setAttribute("role", "option");
      item.setAttribute("aria-selected", String(option.selected));
      const disabled = option.disabled || (option.parentElement instanceof HTMLOptGroupElement && option.parentElement.disabled);
      item.setAttribute("aria-disabled", String(disabled));
      item.textContent = option.textContent;
      item.addEventListener("pointerdown", (event) => event.preventDefault());
      item.addEventListener("click", () => {
        if (disabled) return;
        select.value = option.value;
        select.dispatchEvent(new Event("change", { bubbles: true }));
        close(true);
      });
      menu.append(item);
    });
    document.body.append(menu);
    const rect = trigger.getBoundingClientRect();
    const availableBelow = window.innerHeight - rect.bottom - 8;
    const height = Math.min(menu.scrollHeight, 264, Math.max(96, window.innerHeight - 16));
    const above = availableBelow < Math.min(height, 140) && rect.top > availableBelow;
    const width = Math.min(Math.max(rect.width, 180), Math.max(120, window.innerWidth - 16));
    menu.style.width = `${width}px`;
    menu.style.left = `${Math.max(8, Math.min(rect.left, window.innerWidth - width - 8))}px`;
    menu.style.top = `${Math.max(8, above ? rect.top - height - 4 : rect.bottom + 4)}px`;
    menu.style.maxHeight = `${height}px`;
    openMenu = menu;
    openTrigger = trigger;
    openSelect = select;
    trigger.setAttribute("aria-expanded", "true");
    activeIndex = Math.max(0, select.selectedIndex);
    moveActive(activeIndex);
  };

  selects.forEach((select) => {
    if (!select.id) return;
    const wrapper = document.createElement("span");
    wrapper.className = "styled-select";
    select.before(wrapper);
    wrapper.append(select);
    select.hidden = true;
    select.tabIndex = -1;
    select.setAttribute("aria-hidden", "true");
    const trigger = document.createElement("button");
    trigger.type = "button";
    trigger.className = "styled-select-trigger";
    trigger.setAttribute("aria-label", select.getAttribute("aria-label") || "选择选项");
    trigger.setAttribute("aria-haspopup", "listbox");
    trigger.setAttribute("aria-controls", `${select.id}-menu`);
    trigger.setAttribute("aria-expanded", "false");
    const label = document.createElement("span");
    label.className = "styled-select-label";
    trigger.append(label);
    wrapper.append(trigger);
    const refresh = (): void => {
      label.textContent = select.selectedOptions[0]?.textContent || "请选择";
      trigger.setAttribute("aria-label", `${select.getAttribute("aria-label") || "选择选项"}：${label.textContent}`);
      // Keep an already-focused picker in place while its native select is busy.
      trigger.setAttribute("aria-disabled", String(select.disabled));
      trigger.tabIndex = select.disabled ? -1 : 0;
      if (select.disabled && openSelect === select) close();
    };
    refreshers.push(refresh);
    refresh();
    select.addEventListener("change", refresh);
    new MutationObserver(refresh).observe(select, { attributes: true, attributeFilter: ["disabled"] });
    trigger.addEventListener("click", () => show(select, trigger));
    trigger.addEventListener("keydown", (event) => {
      if (select.disabled) return;
      if (event.key === "Escape") { close(true); event.preventDefault(); return; }
      if (event.key === "Tab") { close(); return; }
      if (event.key === "Enter" || event.key === " ") {
        event.preventDefault();
        if (openTrigger === trigger && openMenu) {
          openMenu.querySelectorAll<HTMLElement>("[role='option']")[activeIndex]?.click();
        } else show(select, trigger);
        return;
      }
      if (event.key === "ArrowDown" || event.key === "ArrowUp" || event.key === "Home" || event.key === "End") {
        event.preventDefault();
        if (openTrigger !== trigger) show(select, trigger);
        if (event.key === "Home") moveActive(0);
        else if (event.key === "End") moveActive(select.options.length - 1);
        else moveActive(activeIndex + (event.key === "ArrowDown" ? 1 : -1));
      }
    });
  });
  document.addEventListener("pointerdown", (event) => {
    if (openMenu && !openMenu.contains(event.target as Node) && !openTrigger?.contains(event.target as Node)) close();
  });
  window.addEventListener("scroll", (event) => {
    if (openMenu?.contains(event.target as Node)) return;
    close();
  }, true);
  window.addEventListener("resize", () => close());
  window.addEventListener("blur", () => close());
  refreshAll = () => refreshers.forEach((refresh) => refresh());
}
