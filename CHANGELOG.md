# Release v0.27.1

## What's Changed

### Hosts using many runbooks with files

- Messages from regency can now be up to 64 MB (4 MB before). A host whose
  desired states name many runbooks with large files could exceed the former
  limit, and then received neither its state nor its tasks.
