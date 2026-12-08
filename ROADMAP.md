# Roadmap

This page shows where virtmanager-mcp is going. Each feature names something you will be able to do with the server, and
features can change. The [designs](docs/design/README.md) say how each built feature works, and
[`TODO.md`](TODO.md) holds the open work. What the project is for, and what it leaves out, is in the
[project goals](docs/goals.md).

## Features

The features are in the order I take them up. Each one needs an approved design before it is built.

| Feature | Status | What it gives you |
| -- | -- | -- |
| A clean VM in seconds | Done | Agents get a disposable VM from a template that the operator prepared, return it to the template's state, and let it expire after a set lifetime. |
| Reliable interaction with a live guest | Done | Agents know when a guest is ready and do not lose input, with or without a guest agent, in installers, bootloaders, Windows and appliances. |
| Moving code and results in and out | Done | Agents push a checkout into a VM and pull artifacts or logs back without passing them through their own context. |
| Seeing what happened | Done | Agents find out why something failed in a guest, from console output captured from the first byte, VM events and resource statistics. |
| Custom templates and images | Done | Agents test images built anywhere, such as installer ISOs and disk images, and keep a prepared VM as a template. |
| Several VMs together | Planned | Agents test small networks, such as a client and a server, including mDNS between guests, on networks that the server creates and deletes. |
| Operator trust and control | Planned | Operators let agents run with less supervision, with an audit log of changing calls, network policies for each VM, scoping per session and tested `qemu:///session` support. |

The [changelog](CHANGELOG.md) lists what has shipped.

## Parked ideas

No feature includes these yet:

- Building templates from a cloud image URL and checksum, which means trusting outside images.
- PCI device passthrough.
- Remote libvirt hosts, such as `qemu+ssh://`, which need a redesign of file transfer first.

## Not planned

- Other hypervisors, other libvirt drivers such as Xen or LXC, and cloud providers.
- A graphical interface like virt-manager's. Use [virt-manager](https://virt-manager.org) for that.
- Building images. The server boots built images but does not build them.
- A host shared by people who do not trust each other.

To propose a feature, [open an issue](https://github.com/jonatsu/virt-manager-mcp/issues).
