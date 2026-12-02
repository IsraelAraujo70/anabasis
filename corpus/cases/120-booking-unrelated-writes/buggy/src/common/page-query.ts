/** Which page of a list endpoint to return, from the query string. */
export class PageQuery {
  page = 1;
  size = 20;

  constructor(init?: Partial<PageQuery>) {
    Object.assign(this, init);
  }

  offset(): number {
    return (this.page - 1) * this.size;
  }
}
