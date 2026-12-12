const root = document.documentElement;
const motionPreference = window.matchMedia("(prefers-reduced-motion: reduce)");
const motionToggle = document.querySelector("#motion-toggle");
const cover = document.querySelector("#idea");
const portrait = cover.querySelector(".portrait");
let manuallyPaused = false;

try {
  manuallyPaused = localStorage.getItem("engram-motion-paused") === "true";
} catch {
  // The page also works when browser storage is unavailable.
}

function syncMotion() {
  const paused = manuallyPaused || motionPreference.matches;
  root.dataset.motion = paused ? "paused" : "playing";
  if (paused) {
    clearLens();
    document.querySelectorAll(".boot-line").forEach((line) => {
      line.classList.add("boot-revealed");
    });
  }
  motionToggle.setAttribute("aria-pressed", String(paused));
  motionToggle.querySelector(".motion-label").textContent =
    motionPreference.matches
      ? "Reduced motion enabled"
      : paused
        ? "Resume motion"
        : "Pause motion";
  motionToggle.querySelector(".motion-icon").textContent = paused ? "▷" : "Ⅱ";
  motionToggle.disabled = motionPreference.matches;
}

syncMotion();
document.querySelectorAll(".boot-line").forEach((line) => {
  line.addEventListener("animationend", () => line.classList.add("boot-revealed"), { once: true });
});
motionPreference.addEventListener("change", syncMotion);
motionToggle.addEventListener("click", () => {
  manuallyPaused = !manuallyPaused;
  try {
    localStorage.setItem("engram-motion-paused", String(manuallyPaused));
  } catch {
    // Keep the in-page control usable without persistent preferences.
  }
  syncMotion();
});

if ("IntersectionObserver" in window) {
  const observer = new IntersectionObserver(
    (entries) => {
      for (const entry of entries) {
        if (entry.isIntersecting) {
          entry.target.classList.add("visible");
          observer.unobserve(entry.target);
        }
      }
    },
    { threshold: 0.08 },
  );
  root.classList.add("js-motion");
  document
    .querySelectorAll(".reveal")
    .forEach((element) => observer.observe(element));
}

const menuToggle = document.querySelector(".menu-toggle");
const mobileNav = document.querySelector("#mobile-nav");

function closeMenu() {
  menuToggle.setAttribute("aria-expanded", "false");
  menuToggle.setAttribute("aria-label", "Open navigation");
  mobileNav.hidden = true;
}

menuToggle.addEventListener("click", () => {
  const expanded = menuToggle.getAttribute("aria-expanded") !== "true";
  menuToggle.setAttribute("aria-expanded", String(expanded));
  menuToggle.setAttribute(
    "aria-label",
    expanded ? "Close navigation" : "Open navigation",
  );
  mobileNav.hidden = !expanded;
});
mobileNav.addEventListener("click", (event) => {
  if (event.target.closest("a")) closeMenu();
});
document.addEventListener("keydown", (event) => {
  if (event.key === "Escape" && !mobileNav.hidden) {
    closeMenu();
    menuToggle.focus();
  }
});
document.addEventListener("click", (event) => {
  if (!event.target.closest(".site-header") && !mobileNav.hidden) closeMenu();
});
window.matchMedia("(min-width: 1051px)").addEventListener("change", closeMenu);

const folios = [...document.querySelectorAll("[data-folio]")];
const folioLinks = [...document.querySelectorAll("[data-folio-link]")];
const nextFolio = document.querySelector("#next-folio");
const folioTitles = [
  "The idea",
  "How it works",
  "Get started",
  "Agent notes",
  "The machine",
  "Vocabulary",
  "Wake up",
  "Honest limits",
];
const machineStart = folios.findIndex((folio) =>
  folio.classList.contains("folio-machine"),
);
let activeFolio = -1;
let folioFrame;

const [ink, signal] = portrait.querySelectorAll("img");
const plateToggle = document.querySelector("#plate-toggle");

function updateTheme() {
  const night =
    (activeFolio >= machineStart && machineStart !== -1) ||
    (folios[activeFolio] === cover && cover.classList.contains("signal"));
  root.dataset.theme = night ? "machine" : "manuscript";
  document.querySelector('meta[name="theme-color"]').content =
    night ? "#06070a" : "#f9f7f0";
}

// The second plate is optional. Keep the engraving usable on a slow connection.
function enablePlate() {
  plateToggle.hidden = false;
}
if (signal.naturalWidth) enablePlate();
else signal.addEventListener("load", enablePlate, { once: true });

function clearLens() {
  portrait.classList.remove("exploring");
}

plateToggle.addEventListener("pointermove", (event) => {
  if (
    event.pointerType !== "mouse" ||
    root.dataset.motion === "paused" ||
    cover.classList.contains("signal")
  ) return;
  const bounds = portrait.getBoundingClientRect();
  // Keep the lens inside the print so it never shows a cut edge.
  const x = (event.clientX - bounds.left) / bounds.width;
  const y = (event.clientY - bounds.top) / bounds.height;
  const radius = Math.min(x, y, 1 - x, 1 - y, 0.16);
  if (radius <= 0) return clearLens();
  portrait.style.setProperty("--radius", radius * 100 + "%");
  portrait.style.setProperty("--x", x * 100 + "%");
  portrait.style.setProperty("--y", y * 100 + "%");
  portrait.classList.add("exploring");
});
plateToggle.addEventListener("pointerleave", clearLens);

function flipPlate() {
  clearLens();
  const night = cover.classList.toggle("signal");
  ink.setAttribute("aria-hidden", String(night));
  signal.setAttribute("aria-hidden", String(!night));
  plateToggle.querySelector("span").textContent = night
    ? "Return to ink"
    : "Reveal machine";
  updateTheme();
}

plateToggle.addEventListener("click", () => {
  if (!document.startViewTransition || root.dataset.motion === "paused") {
    flipPlate();
    return;
  }
  const bounds = portrait.getBoundingClientRect();
  const x = bounds.left + bounds.width * 0.66;
  const y = bounds.top + bounds.height * 0.33;
  root.style.setProperty("--origin", `${x}px ${y}px`);
  document.startViewTransition(flipPlate);
});

function updateFolio() {
  folioFrame = undefined;
  const midpoint = window.innerHeight / 2;
  let index = folios.findIndex((folio) => {
    const bounds = folio.getBoundingClientRect();
    return bounds.top <= midpoint && bounds.bottom > midpoint;
  });
  if (index === -1) index = 0;
  if (index === activeFolio) return;
  activeFolio = index;
  updateTheme();
  for (const link of folioLinks) {
    const machineGroup = index >= machineStart && machineStart !== -1 &&
      link.hash === "#machine-boot" && link.closest(".chapter-nav");
    if (link.hash === `#${folios[index].id}` || machineGroup) {
      link.setAttribute("aria-current", "location");
    } else {
      link.removeAttribute("aria-current");
    }
  }
  const nextIndex = (index + 1) % folios.length;
  nextFolio.href = `#${folios[nextIndex].id}`;
  nextFolio.setAttribute(
    "aria-label",
    nextIndex === 0
      ? "Return to the first page"
      : `Next page: ${folioTitles[nextIndex]}`,
  );
  document.querySelector("#current-page").textContent =
    folios[index].dataset.folio;
  document.querySelector("#page-cue").textContent =
    nextIndex === 0 ? "Back to the start" : folioTitles[nextIndex];
  nextFolio.querySelector(".page-arrow").textContent =
    nextIndex === 0 ? "↑" : "↓";
}

function scheduleFolioUpdate() {
  if (folioFrame === undefined) folioFrame = requestAnimationFrame(updateFolio);
}

// Links, touch scrolling, and keyboard navigation retain their native behavior.
window.addEventListener("scroll", scheduleFolioUpdate, { passive: true });
window.addEventListener("resize", scheduleFolioUpdate);
window.addEventListener("pageshow", scheduleFolioUpdate);
updateFolio();

const pagedViewport = window.matchMedia(
  "(min-width: 761px) and (min-height: 621px)",
);
let lastWheelAt = 0;
let wheelDistance = 0;
let wheelHandled = false;
let wheelLockedUntil = 0;

window.addEventListener(
  "wheel",
  (event) => {
    // Long pages and horizontal or zoom gestures need their ordinary browser behavior.
    if (
      !pagedViewport.matches ||
      event.ctrlKey ||
      event.metaKey ||
      event.shiftKey ||
      Math.abs(event.deltaX) >= Math.abs(event.deltaY) ||
      folios.some((folio) => folio.offsetHeight > window.innerHeight + 1)
    )
      return;

    const now = performance.now();
    if (now - lastWheelAt > 220) {
      wheelDistance = 0;
      wheelHandled = false;
    }
    lastWheelAt = now;
    event.preventDefault();
    if (wheelHandled || now < wheelLockedUntil) return;

    const unit =
      event.deltaMode === 1
        ? 16
        : event.deltaMode === 2
          ? window.innerHeight
          : 1;
    wheelDistance += event.deltaY * unit;
    if (Math.abs(wheelDistance) < 28) return;

    updateFolio();
    const index = Math.max(
      0,
      Math.min(folios.length - 1, activeFolio + Math.sign(wheelDistance)),
    );
    wheelHandled = true;
    const paused = root.dataset.motion === "paused";
    wheelLockedUntil = now + (paused ? 100 : 700);
    folios[index].scrollIntoView({
      behavior: paused ? "instant" : "smooth",
      block: "start",
    });
  },
  { passive: false },
);

const cycle = {
  observe: {
    command: "engram work next",
    output:
      "Your next piece of work is ready.\n\n  Improve the search experience\n  Acceptance: relevant results come first\n\nRemembered constraint\n  Keep the search index on the local host.",
    aside: "First, understand the work.",
    description:
      "Find what you hold, what is ready, and what changed. Start with the context that matters.",
  },
  claim: {
    command: "engram work claim <item>",
    output:
      "Ownership, made explicit.\n\n  Improve the search experience\n  One executor holds the current run.\n  The claim is time-limited and renewable.\n\nBegin with a bounded piece of work.",
    aside: "A clear intention. A steady hand.",
    description:
      "Claim a ready item to take responsibility for its execution. Permission to change files is handled separately.",
  },
  capture: {
    command: 'engram work note "Rank exact matches first"',
    output:
      "A decision becomes shared context.\n\n  Rank exact matches first\n  Recorded in the work history.\n  Shared with other participants.\n\nOne note, carried into the work record.",
    aside: "Leave the next mind a useful mark.",
    description:
      "Record a finding or decision. Engram checkpoints your progress and makes the note available to other participants.",
  },
  complete: {
    command: 'engram work done "Search ranking verified"',
    output:
      "Completion is checked, then sealed.\n\n  Recorded evidence checked\n  Required child work accounted for\n  Open obligations must be resolved\n\nAn immutable record of the finished work.",
    aside: "The work ends. Its memory remains.",
    description:
      "Engram checks recorded evidence before sealing the run. Report publication is planned.",
  },
};

// Both tab groups support the WAI-ARIA keyboard pattern as well as clicks.
function bindTabs(tabs, activate) {
  function select(tab, focus = false) {
    for (const candidate of tabs) {
      const selected = candidate === tab;
      candidate.setAttribute("aria-selected", String(selected));
      candidate.tabIndex = selected ? 0 : -1;
      candidate.classList.toggle("active", selected);
    }
    activate(tab);
    if (focus) tab.focus();
  }

  tabs.forEach((tab, index) => {
    tab.addEventListener("click", () => select(tab));
    tab.addEventListener("keydown", (event) => {
      const vertical =
        tab.parentElement.getAttribute("aria-orientation") === "vertical";
      let next;
      if (event.key === (vertical ? "ArrowDown" : "ArrowRight"))
        next = (index + 1) % tabs.length;
      if (event.key === (vertical ? "ArrowUp" : "ArrowLeft"))
        next = (index - 1 + tabs.length) % tabs.length;
      if (event.key === "Home") next = 0;
      if (event.key === "End") next = tabs.length - 1;
      if (next !== undefined) {
        event.preventDefault();
        select(tabs[next], true);
      }
    });
  });
  select(
    tabs.find((tab) => tab.getAttribute("aria-selected") === "true") || tabs[0],
  );
}

bindTabs([...document.querySelectorAll("[data-step]")], (tab) => {
  const selected = tab.dataset.step;
  const step = cycle[selected];
  document
    .querySelector("#cycle-panel")
    .setAttribute("aria-labelledby", tab.id);
  document.querySelector("#demo-command").textContent = step.command;
  document.querySelector("#demo-output").textContent = step.output;
  document.querySelector("#demo-aside").textContent = step.aside;
  document.querySelector("#demo-description").textContent = step.description;
  document.querySelectorAll(".diagram-node").forEach((node) => {
    node.classList.toggle("active", node.dataset.node === selected);
  });
});

const compactViewport = window.matchMedia("(max-width: 760px)");
function syncCycleOrientation() {
  document
    .querySelector(".cycle-steps")
    .setAttribute(
      "aria-orientation",
      compactViewport.matches ? "horizontal" : "vertical",
    );
}
syncCycleOrientation();
compactViewport.addEventListener("change", syncCycleOrientation);

const setupCode = document.querySelector("#setup-code");
const commands = {
  unix: setupCode.textContent,
  windows:
    '# 01 — Build from source (Git + Rust required)\ngit clone https://github.com/grlap/Engram.git\ncd Engram\ncargo install --path .\n\n# 02 — Open a local notebook (PowerShell)\n$env:ENGRAM_HOME = "$env:USERPROFILE/.engram"\nengram init\nengram work next',
};
function bindCopyButton(button, codeElement, feedbackElement, copiedMessage) {
  let feedbackTimer;
  button.addEventListener("click", async () => {
    button.disabled = true;
    clearTimeout(feedbackTimer);
    try {
      await navigator.clipboard.writeText(codeElement.textContent);
      button.querySelector("span").textContent = "Copied";
      feedbackElement.textContent = copiedMessage;
    } catch {
      const selection = window.getSelection();
      const range = document.createRange();
      range.selectNodeContents(codeElement);
      selection.removeAllRanges();
      selection.addRange(range);
      button.querySelector("span").textContent = "Selected";
      feedbackElement.textContent =
        "Clipboard unavailable. Commands selected; use your browser’s Copy command.";
    } finally {
      button.disabled = false;
      feedbackTimer = setTimeout(() => {
        button.querySelector("span").textContent = "Copy";
      }, 2500);
    }
  });
  return () => {
    clearTimeout(feedbackTimer);
    button.querySelector("span").textContent = "Copy";
    feedbackElement.textContent = "";
  };
}

const resetSetupCopy = bindCopyButton(
  document.querySelector("#copy-setup"),
  setupCode,
  document.querySelector("#copy-feedback"),
  "Setup commands copied to clipboard.",
);

bindTabs([...document.querySelectorAll("[data-os]")], (tab) => {
  setupCode.textContent = commands[tab.dataset.os];
  document
    .querySelector("#setup-code-panel")
    .setAttribute("aria-labelledby", tab.id);
  resetSetupCopy();
});

bindCopyButton(
  document.querySelector("#copy-connect"),
  document.querySelector("#connect-code"),
  document.querySelector("#connect-copy-feedback"),
  "Connection commands copied to clipboard.",
);
