Federation through an Edge API hub (experimental)
=================================================

.. warning::

   Experimental. The wire protocol (``proto/federation_edge.proto``) and the
   settings on this page can change without notice.

A federation is a set of clusters (members) that share one job queue, the
*hub*. Members connect to the hub; the hub never connects to a member. A member
claims a job that fits its free GPUs, runs it as a normal local job, and reports
its start and end to the hub. A Beacon manager with its Edge API or a
``spurctld`` with ``[federation_hub]`` can be the hub.

Member settings
---------------

``[federation]`` in ``spur.conf`` of each member cluster. **Reload: restart.**

.. list-table::
   :header-rows: 1

   * - Field
     - Type
     - Default
     - Meaning
   * - ``hub``
     - string
     - unset
     - Hub address, e.g. ``"http://hub:7443"``. When set, the Raft leader runs
       the member loop, and ``spurctld`` sends federation CLI requests to the hub.
   * - ``token_file``
     - string
     - unset
     - File with the member's bearer token. Required when ``hub`` is set.
   * - ``labels``
     - table
     - empty
     - Labels that jobs can select with ``--cluster-constraint``, e.g.
       ``gpu-model = "mi300x"``.
   * - ``max_jobs``
     - integer
     - ``0`` (8)
     - Maximum federation jobs that run on this member at the same time.
   * - ``work_dir``
     - string
     - ``""`` (``/var/tmp/spur-fed``)
     - Work and output directory for federation jobs. It must exist on the
       compute nodes.
   * - ``poll_ms``
     - integer
     - ``0`` (1000)
     - Member loop interval in milliseconds.

A federation job runs locally under the name ``fed:<hub job>:<attempt>``. A new
leader finds its runs again from these names.

Hub settings
------------

``[federation_hub]`` in ``spur.conf`` of the controller that is the hub.
**Reload: restart.** The hub keeps its queue in ``federation_hub.json`` in the
state directory.

.. list-table::
   :header-rows: 1

   * - Field
     - Type
     - Default
     - Meaning
   * - ``enabled``
     - bool
     - ``false``
     - Serve the Edge API.
   * - ``listen``
     - string
     - ``""`` (``0.0.0.0:7443``)
     - Listen address.
   * - ``token_file``
     - string
     - ``""``
     - File with one ``<member> <token>`` line per member.
   * - ``claimed_timeout_secs``
     - integer
     - ``0`` (120)
     - A claimed job that does not start in this time goes back to the queue.
   * - ``running_stale_secs``
     - integer
     - ``0`` (900)
     - A running job whose member sends no heartbeat for this time goes back to
       the queue.
   * - ``member_stale_secs``
     - integer
     - ``0`` (30)
     - A member with no heartbeat for this time is not healthy.

Submitting and managing federation jobs
---------------------------------------

On a member, ``spurctld`` checks the user as for a local job and then sends the
request to the hub with the member token.

``sbatch -M <cluster>`` (``--clusters``)
   Submits to the hub, pinned to one member. ``-M`` with the local cluster name
   submits a normal local job.

``sbatch --cluster-constraint key=value[,key=value]``
   Submits to the hub. Any healthy member with all the labels can run the job.

``squeue --federation``
   Shows the local jobs and the hub jobs, with a ``CLUSTER`` column. For a hub
   job, ``NODELIST`` is the job ID on the member that runs it, and a waiting
   job shows the hub's reason (for example, no member matches the labels).

``scancel <federated job ID>``
   Cancels the hub job. The member that runs it stops the local job. Only the
   owner, an operator, or an administrator can cancel.

Only batch scripts can go to the hub. A federated job ID is above every local
job ID: ``(origin << 26) | (hash(hub job ID) & 0x3ffffff)``, where ``origin``
(1–63) comes from the submitting cluster name.
