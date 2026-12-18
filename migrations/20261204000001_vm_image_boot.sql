-- How a VM made from an OCI image boots it: OverlayBD, the image as a block
-- device loaded lazily from an OverlayBD pool's registry, or EROFS, the image
-- flattened into a read-only EROFS image on the VM's host, mapped into the
-- guest through virtio-pmem.
CREATE TYPE image_boot AS ENUM ('OVERLAYBD', 'EROFS');

ALTER TABLE vms ADD COLUMN image_boot image_boot;
UPDATE vms SET image_boot = 'OVERLAYBD' WHERE image_ref IS NOT NULL;
ALTER TABLE vms ADD CONSTRAINT vms_image_boot_with_image_ref
    CHECK ((image_ref IS NULL) = (image_boot IS NULL));

-- The image an EROFS VM boots: its image_ref pinned to the manifest digest
-- its host's import resolved it to. Set when the import finishes.
ALTER TABLE vms ADD COLUMN image_resolved_ref TEXT;
ALTER TABLE vms ADD CONSTRAINT vms_image_resolved_ref_is_erofs
    CHECK (image_resolved_ref IS NULL OR image_boot = 'EROFS');

-- Whether the host's node boots OCI images from EROFS, as it reports it. The
-- scheduler places EROFS VMs only on hosts that do.
ALTER TABLE hosts ADD COLUMN erofs_image_boot BOOLEAN NOT NULL DEFAULT FALSE;
