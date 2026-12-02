import { CSPProvider } from "@base-ui/react/csp-provider";
import { render, screen, waitFor, within } from "@testing-library/react";
import { userEvent } from "@testing-library/user-event";
import type { ReactNode } from "react";
import { describe, expect, it } from "vitest";
import { AlertDialog, AlertDialogContent, AlertDialogTitle } from "./alert-dialog";
import { Button } from "./button";
import { Dialog, DialogContent, DialogDescription, DialogTitle, DialogTrigger } from "./dialog";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from "./dropdown-menu";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "./select";
import {
  Table,
  TableBody,
  TableCaption,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
  TableRowHeader,
} from "./table";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "./tabs";
import { Toaster, ToastProvider, useToastManager } from "./toast";
import { Tooltip, TooltipContent, TooltipProvider, TooltipTrigger } from "./tooltip";

/** As the app mounts them: Base UI writes no `<style>` element the policy would refuse. */
function strict(children: ReactNode) {
  return render(<CSPProvider disableStyleElements>{children}</CSPProvider>);
}

const inlineStyles = () => document.querySelectorAll("style").length;

describe("the table", () => {
  it("is named by its caption, with column and row headers", () => {
    strict(
      <Table>
        <TableCaption>Endpoints</TableCaption>
        <TableHeader>
          <TableRow>
            <TableHead>Name</TableHead>
            <TableHead>Status</TableHead>
          </TableRow>
        </TableHeader>
        <TableBody>
          <TableRow>
            <TableRowHeader>primary</TableRowHeader>
            <TableCell>Up</TableCell>
          </TableRow>
        </TableBody>
      </Table>,
    );
    const table = screen.getByRole("table", { name: "Endpoints" });
    expect(
      within(table)
        .getAllByRole("columnheader")
        .map((h) => h.textContent),
    ).toEqual(["Name", "Status"]);
    expect(within(table).getByRole("rowheader")).toHaveTextContent("primary");
    expect(within(table).getByRole("cell")).toHaveTextContent("Up");
  });
});

describe("the dialog", () => {
  it("takes focus, closes on Escape and gives focus back to what opened it", async () => {
    const user = userEvent.setup();
    strict(
      <Dialog>
        <DialogTrigger render={<Button />}>Open</DialogTrigger>
        <DialogContent closeLabel="Close">
          <DialogTitle>Example dialog</DialogTitle>
          <DialogDescription>Something to read.</DialogDescription>
        </DialogContent>
      </Dialog>,
    );
    const trigger = screen.getByRole("button", { name: "Open" });
    await user.click(trigger);
    const dialog = await screen.findByRole("dialog", { name: "Example dialog" });
    expect(dialog).toHaveAccessibleDescription("Something to read.");
    await waitFor(() => expect(dialog).toContainElement(document.activeElement as HTMLElement));

    await user.keyboard("{Escape}");
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
    expect(trigger).toHaveFocus();
  });

  it("closes from its own close button", async () => {
    const user = userEvent.setup();
    strict(
      <Dialog defaultOpen>
        <DialogContent closeLabel="Close">
          <DialogTitle>Example dialog</DialogTitle>
        </DialogContent>
      </Dialog>,
    );
    await user.click(await screen.findByRole("button", { name: "Close" }));
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
  });

  it("asks for an answer as an alert dialog", async () => {
    strict(
      <AlertDialog defaultOpen>
        <AlertDialogContent>
          <AlertDialogTitle>Delete Example Sports 1?</AlertDialogTitle>
        </AlertDialogContent>
      </AlertDialog>,
    );
    expect(
      await screen.findByRole("alertdialog", { name: "Delete Example Sports 1?" }),
    ).toBeInTheDocument();
  });
});

const TIERS = [
  { value: "standard", label: "Standard" },
  { value: "premium", label: "Premium" },
];

function TierSelect() {
  return (
    <Select items={TIERS} defaultValue="standard">
      <SelectTrigger aria-label="Tier">
        <SelectValue />
      </SelectTrigger>
      <SelectContent>
        {TIERS.map((tier) => (
          <SelectItem key={tier.value} value={tier.value}>
            {tier.label}
          </SelectItem>
        ))}
      </SelectContent>
    </Select>
  );
}

describe("the select", () => {
  it("opens a list of options and shows the one chosen", async () => {
    const user = userEvent.setup();
    strict(<TierSelect />);
    const trigger = screen.getByRole("combobox", { name: "Tier" });
    expect(trigger).toHaveTextContent("Standard");

    await user.click(trigger);
    await user.click(await screen.findByRole("option", { name: "Premium" }));
    await waitFor(() => expect(trigger).toHaveTextContent("Premium"));
  });

  it("writes no style element under the app's policy, though it would without it", async () => {
    const user = userEvent.setup();
    const before = inlineStyles();
    const { unmount } = strict(<TierSelect />);
    await user.click(screen.getByRole("combobox", { name: "Tier" }));
    await screen.findByRole("option", { name: "Premium" });
    expect(inlineStyles()).toBe(before);
    unmount();

    // Without the provider Base UI writes its scrollbar rule inline: the provider is the guard.
    render(<TierSelect />);
    await user.click(screen.getByRole("combobox", { name: "Tier" }));
    await screen.findByRole("option", { name: "Premium" });
    expect(inlineStyles()).toBeGreaterThan(before);
  });
});

describe("the tabs", () => {
  it("move with the arrow keys and show one panel", async () => {
    const user = userEvent.setup();
    strict(
      <Tabs defaultValue="status">
        <TabsList aria-label="Sections">
          <TabsTrigger value="status">Status</TabsTrigger>
          <TabsTrigger value="endpoints">Endpoints</TabsTrigger>
        </TabsList>
        <TabsContent value="status">Status panel</TabsContent>
        <TabsContent value="endpoints">Endpoints panel</TabsContent>
      </Tabs>,
    );
    const status = screen.getByRole("tab", { name: "Status" });
    expect(status).toHaveAttribute("aria-selected", "true");
    expect(screen.getByRole("tabpanel")).toHaveTextContent("Status panel");

    await user.tab();
    expect(status).toHaveFocus();
    await user.keyboard("{ArrowRight}{Enter}");
    const endpoints = screen.getByRole("tab", { name: "Endpoints" });
    await waitFor(() => expect(endpoints).toHaveAttribute("aria-selected", "true"));
    expect(screen.getByRole("tabpanel")).toHaveTextContent("Endpoints panel");
  });
});

describe("the tooltip", () => {
  it("shows on keyboard focus and hides on Escape", async () => {
    const user = userEvent.setup();
    strict(
      <TooltipProvider delay={0}>
        <Tooltip>
          <TooltipTrigger render={<Button aria-label="Copy" />}>C</TooltipTrigger>
          <TooltipContent>Copy the full URL</TooltipContent>
        </Tooltip>
      </TooltipProvider>,
    );
    await user.tab();
    expect(screen.getByRole("button", { name: "Copy" })).toHaveFocus();
    expect(await screen.findByText("Copy the full URL")).toBeInTheDocument();
    await user.keyboard("{Escape}");
    await waitFor(() => expect(screen.queryByText("Copy the full URL")).toBeNull());
  });
});

describe("the dropdown menu", () => {
  it("opens from the keyboard, runs an item and gives focus back", async () => {
    const user = userEvent.setup();
    const chosen: string[] = [];
    strict(
      <DropdownMenu>
        <DropdownMenuTrigger render={<Button />}>Actions</DropdownMenuTrigger>
        <DropdownMenuContent>
          <DropdownMenuItem onClick={() => chosen.push("pause")}>Pause</DropdownMenuItem>
          <DropdownMenuItem onClick={() => chosen.push("resume")}>Resume</DropdownMenuItem>
        </DropdownMenuContent>
      </DropdownMenu>,
    );
    const trigger = screen.getByRole("button", { name: "Actions" });
    await user.tab();
    await user.keyboard("{Enter}");
    const menu = await screen.findByRole("menu");
    // Opened from the keyboard, the menu puts focus on its first item.
    await waitFor(() =>
      expect(within(menu).getByRole("menuitem", { name: "Pause" })).toHaveFocus(),
    );
    await user.keyboard("{ArrowDown}");
    await waitFor(() =>
      expect(within(menu).getByRole("menuitem", { name: "Resume" })).toHaveFocus(),
    );
    await user.keyboard("{Enter}");
    expect(chosen).toEqual(["resume"]);
    await waitFor(() => expect(screen.queryByRole("menu")).toBeNull());
    expect(trigger).toHaveFocus();
  });
});

function SaveButton() {
  const toasts = useToastManager();
  return (
    <Button onClick={() => toasts.add({ title: "Saved", description: "Example Sports 1" })}>
      Save
    </Button>
  );
}

describe("the toaster", () => {
  it("announces a toast in its region, and the toast closes from its button", async () => {
    const user = userEvent.setup();
    strict(
      <ToastProvider>
        <SaveButton />
        <Toaster closeLabel="Close" />
      </ToastProvider>,
    );
    await user.click(screen.getByRole("button", { name: "Save" }));
    const region = await screen.findByRole("region", { name: "Notifications" });
    expect(region).toHaveAttribute("aria-live", "polite");
    expect(await within(region).findByText("Saved")).toBeInTheDocument();
    // Hidden from screen readers until the toasts are hovered or focused (F6 reaches them),
    // so a polite announcement does not read a close button out each time.
    expect(within(region).queryByRole("button", { name: "Close" })).toBeNull();
    await user.hover(within(region).getByRole("dialog", { name: "Saved" }));
    await user.click(await within(region).findByRole("button", { name: "Close" }));
    await waitFor(() => expect(within(region).queryByText("Saved")).toBeNull());
  });
});
