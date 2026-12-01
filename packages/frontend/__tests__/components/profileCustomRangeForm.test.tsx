/** @vitest-environment jsdom */

import React from "react";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { ProfilePeriodSelector } from "@/app/u/[username]/ProfilePageClient";

const push = vi.fn();

vi.mock("next/navigation", () => ({ useRouter: () => ({ push }) }));
vi.mock("next/link", () => ({
  default: ({
    children,
    href,
    ...props
  }: React.AnchorHTMLAttributes<HTMLAnchorElement> & { prefetch?: boolean }) => {
    delete props.prefetch;
    return (
      <a href={typeof href === "string" ? href : ""} {...props}>
        {children}
      </a>
    );
  },
}));

afterEach(() => {
  cleanup();
  push.mockClear();
});

function renderSelector() {
  render(
    <ProfilePeriodSelector username="alice" current="all" customRange={null} />,
  );
  fireEvent.click(screen.getByRole("button", { name: "Custom" }));
}

function setRange(from: string, to: string) {
  fireEvent.change(screen.getByLabelText("Start date"), {
    target: { value: from },
  });
  fireEvent.change(screen.getByLabelText("End date"), {
    target: { value: to },
  });
}

describe("profile custom range form", () => {
  it("rejects a range longer than 370 days and says why", () => {
    renderSelector();
    setRange("2025-11-26", "2026-12-01");

    expect(screen.getByRole("alert").textContent).toBe(
      "Choose a range of 370 days or fewer.",
    );
    const apply = screen.getByRole("button", { name: "Apply" });
    expect((apply as HTMLButtonElement).disabled).toBe(true);
    fireEvent.submit(apply.closest("form")!);
    expect(push).not.toHaveBeenCalled();
  });

  it("applies a range of exactly 370 days", () => {
    renderSelector();
    setRange("2025-11-27", "2026-12-01");

    expect(screen.queryByRole("alert")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Apply" }));
    expect(push).toHaveBeenCalledWith(
      "/u/alice?period=custom&from=2025-11-27&to=2026-12-01",
    );
  });
});
