-- Firecracker takes only letters, digits and underscores in a drive id, so
-- the upper disk of an EROFS VM is image_upper, not image-upper.
UPDATE vm_disks SET logical_name = 'image_upper' WHERE logical_name = 'image-upper';
