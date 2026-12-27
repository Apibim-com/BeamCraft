# A15 weld geometry

Status: **implemented slice; the limits are listed at the end.** The attributes are defined in the
[domain vocabulary](../contracts/f10-domain-vocabulary-v0.1.md) section 2.2, the command rules in
[F04](../contracts/f04-model-and-commands-v0.1.md). [A06](a06-welds.md) describes the weld element
and its assembly step.

A weld may have a **line**. The line gives it a solid, a length and a volume, and the view draws it.

```text
beamcraft create-weld ... [--type fillet|butt] [--width MM] [--path contact|X,Y,Z;X,Y,Z;...]
                          [--all-around true|false] [--contour none|flush|concave|convex]
beamcraft update-weld --store ROOT --target WELD_UUID [--name TEXT] [--type fillet|butt]
                      [--size MM] [--width MM] [--location workshop|site]
                      [--side arrow|other|both] [--path contact|none|X,Y,Z;X,Y,Z;...]
                      [--all-around true|false] [--contour none|flush|concave|convex]
beamcraft welds --store ROOT
```

## Where the code is

| Module | What it does |
|---|---|
| `beamcraft_kernel::joint` | `joint_edges`: the straight lines where two closed bodies meet, and beside each the open sector with one body on each side: the two directions along the surfaces, the direction into the joint and the angle |
| `steel::engine::weld_joint` | `joint_line`: which of those lines the weld takes, joined into runs, with the directions of the cross-section; the user's points as one run |
| `steel::engine::weld` | `solid`: the certified solid along the runs; `scene_element`: the same as a view draws it |
| `steel::model::command` | `CreateWeld`, `UpdateWeld` (`apply` gives the whole patched weld), `WeldLine`, `WeldRun` |
| `steel::layer` | `Weld`, `WeldPath`; `replace_weld` replaces the properties and the line as a whole and removes the old solid |
| `beamcraft_commands::weld` | `create_weld`, `update_weld`, `welds`, `follow_edited_parts`, `attach_weld_scene` |

## Rules

**Finding the line.** The kernel intersects the surfaces of the two bodies with a tolerance that
absorbs only the rounding of stored meshes (0.01 mm). Parallel flat faces that look at each other
across a fit-up gap of up to 3 mm meet as well, so a stiffener cut with clearance is welded to the
flanges it stands between. The line then lies on the surface that runs on past the joint, and the
weld covers the gap. A flat end that stands on a curved or inclined surface, such as a gusset on a
round tube, touches it on one line at most and leaves a wedge at its edges. While that wedge is at
most 3 mm, the end is moved on along its normal until its edges reach the surface, and the lines
there are the outline of the joint: they lie on the surface, on both sides of the plate, up to the
corners the end really has (a corner cut at the foot shortens them). If none of this gives a line,
the search tries once more with the contact tolerance of the model checks (0.5 mm), for parts
modelled with a small overlap. Which sector around a line is open is decided by
the exact point classification.

**Fillet or butt.** A fillet weld needs a corner: an open sector of 20 to 160 degrees. Parts that
meet flush have none, and the refusal says to use a butt weld. A butt weld takes any line.

**Side.** Each line opens in one direction, away from the inside of the joint. The longest line
gives the `arrow` side; equal lines are told apart by their direction in the main part, so the
choice turns with that part. `other` is the lines that open the opposite way, `both` is the two
together, and `allAround` takes the whole outline.

**Line by points.** One run. A segment that lies on a line of the joint takes its directions;
any other segment stands upright (up is Z, or X on a nearly vertical segment). The side is symbol
data only.

**One weld on a line.** A weld that would lie on another weld of the same type between the same two
parts, in either order, is refused with `DEPENDENCY_CONFLICT`, on create and on edit: the metal would
be counted and drawn twice. Lying on it means more than 1 mm of one line, within the contact
tolerance, open the same way; so the two sides of a rib, or two pieces one after the other, are
separate welds. A pair a model already has does not hold back an edit of either weld. A weld without
a line has no place to compare.

**Solid.** One prism for each segment, extruded by the kernel with its volume certificate:

- fillet: the triangle between two legs of the weld size, `size² / 2 · sin(angle) · length`;
- butt: a rectangle, `width · size · length`, centred on the joint and going in from its face. It
  overlaps the metal of the parts, which are not cut.

Segments meet as plain butt joins, so the length is exactly the length of the runs. The corners are
rounded to float32, as the mesh stores them, so neighbouring segments share one point. A weld has no
material, so its mass is unknown. The view raises the face of a butt weld by 0.05 mm: it lies in
the surface of the parts, and two faces at one depth tear the picture.

**Edit.** `update-weld` writes one revision and is one undo unit. Unless only the name changes, the
line and the solid are derived again from the parts, so `--path contact` also refreshes a line.
Parts that give no line for the edited weld refuse the edit. The parts of the weld and its
assembly never change.

**Following the parts.** `update-element` on a welded part derives its welds again in the same
revision:

- a line from the contact follows the new contact. When the parts no longer meet, the weld keeps
  its link and loses the line and the solid, and the edit is not refused. It gets them back when
  the parts meet again;
- a line by points travels rigidly with the main part and does not move with the other part. A
  mirror of the main part is `DEPENDENCY_CONFLICT`.

**Conflicts.** A weld with a line reads the shape and the placement of both parts, so a concurrent
move of either conflicts.

## In the window

- **Create.** Weld tool: click the main part, then the secondary part; the weld is made at once.
  With the line set to By points, two more clicks give its ends, with the same snaps and typed
  distances as other tools. The tool starts with All contacts (`--all-around true`): the weld runs
  along every line where the parts meet. Switched off, the Side field chooses the lines. A refusal
  keeps the main part and is told in the status bar.
- **Edit.** A selected weld shows the same form with its values. Apply sends only the changed
  fields as one `update-weld`. Update line derives an automatic line again.
- **Find.** The properties of a part list its welds.
- **Tab.** In a crowded joint Tab steps through everything under the pointer and Shift+Tab steps
  back. What is offered is outlined and named beside the pointer with the height of its underside
  (`2/5  weld Weld, 6 mm, z 1595`), and a click selects it. A part the
  view cuts open is offered by its section. The tools whose click takes a part, the weld tool among
  them, offer the parts under the pointer the same way.
- **Select.** Select welds and Select bolts switch each kind off on its own: a click and Tab then
  reach what lies behind. The engine has one kind for both, so the window tells them apart by the
  weld listing.

The worker carries both requests and a listing of the welds with its revision; the form is refilled
when the revision changes.

## Limits

- No edge preparation, no intermittent welds, no mitred corners, no drawing symbols.
- Plane cuts, hole edits and grid moves do not derive the welds again; `update-weld --path contact`
  does.
- A weld is not copied with its parts, and one command edits one weld.
- No weld quantity enters a BOM.

## Tests

`crates/kernel/src/joint.rs`, `crates/steel/src/engine/weld_joint.rs` and `weld.rs` (geometry against
analytic values), `crates/steel/tests/layer_authored.rs` (stored records), and
`apps/beamcraft-cli/tests/welds.rs` and `bolt_groups_view.rs` (commands, undo, replay, moves, the
view snapshot).

Provenance: the geometry rules are our own, from the public definitions of a fillet and a square butt
weld; the symbol fields follow the common ISO 2553 symbol structure without quoting its text. No
external product material was used.
